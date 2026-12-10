//! Cross-endpoint object transfer for the native export (stack spec §7).
//!
//! The source is Outer's own S3/R2 bucket; the destination is the operator's
//! artifact store. Both sides stream through a local spool, hash every object,
//! upload with the exact preserved headers (`content-type`, the standard
//! content headers and every `x-amz-meta-*`) signed into the request, and read
//! the destination back to prove size, SHA-256 and header survival before the
//! object is recorded. A mismatch aborts the export; a lost header is never
//! silently dropped.
//!
//! This mirrors Noite's `host/transfer.rs` because the two repositories share
//! no code by design (stack spec §1). The artifact contract is the wire
//! format, pinned by tests against the verifier's rules.

use std::collections::BTreeMap;
#[cfg(test)]
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use anyhow::Context as _;
use futures::StreamExt as _;
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// Header names the copy carries. Cello's object record lives in
/// `content-type` plus `x-amz-meta-*`; the rest are standard object metadata
/// whose loss would change the object's meaning.
const HEADER_NAMES: &[&str] = &[
    "content-type",
    "content-encoding",
    "content-language",
    "content-disposition",
    "cache-control",
];

/// Most header/metadata bytes one object may carry through the copy. S3 caps
/// user metadata at 2 KiB; this leaves room for the standard headers.
pub const MAX_HEADER_VALUE_BYTES: usize = 8 * 1024;
/// One presigned PUT carries at most 5 GiB; larger objects need multipart.
pub const MAX_PUT_BYTES: u64 = 5 * 1024 * 1024 * 1024;
/// S3 rejects an object key over 1024 UTF-8 bytes.
pub const MAX_OBJECT_KEY_BYTES: usize = 1024;
const SIGN_TTL: Duration = Duration::from_secs(3600);
const MAX_LIST_BODY: usize = 16 * 1024 * 1024;

/// No redirects: a presigned URL's authority is the configured store, so a
/// 3xx must surface as a typed failure instead of replaying the signature.
static CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("transfer client")
});

fn client() -> &'static reqwest::Client {
    &CLIENT
}

/// One S3 endpoint + bucket + region.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreLocator {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
}

/// SigV4 credentials for one side. Debug never shows a value.
#[derive(Clone)]
pub struct Keys {
    access_key_id: String,
    secret_access_key: String,
    session_token: Option<String>,
}

impl Keys {
    pub fn new(
        access_key_id: impl Into<String>,
        secret_access_key: impl Into<String>,
        session_token: Option<String>,
    ) -> Self {
        Self {
            access_key_id: access_key_id.into(),
            secret_access_key: secret_access_key.into(),
            session_token,
        }
    }

    /// The credential fields an importer receives in its request body. They
    /// never enter the journal, a receipt or a log line.
    pub fn access_key_id(&self) -> &str {
        &self.access_key_id
    }

    pub fn secret_access_key(&self) -> &str {
        &self.secret_access_key
    }

    pub fn session_token(&self) -> Option<&str> {
        self.session_token.as_deref()
    }
}

impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Keys")
            .field("access_key_id", &"[redacted]")
            .field("secret_access_key", &"[redacted]")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "[redacted]"),
            )
            .finish()
    }
}

/// One object read back: its size, digest, and the headers the copy keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    pub size: u64,
    pub sha256: String,
    /// Lower-case name to exact value, sorted.
    pub headers: Vec<(String, String)>,
}

impl Fetched {
    pub fn header_map(&self) -> BTreeMap<String, String> {
        header_map(&self.headers)
    }
}

pub fn header_map(headers: &[(String, String)]) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
        .collect()
}

pub fn keeps_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    HEADER_NAMES.contains(&name.as_str()) || name.starts_with("x-amz-meta-")
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A kept header value: any non-ASCII or oversized value is refused rather
/// than silently dropped (the artifact manifest requires exact preservation).
fn kept_headers(
    key: &str,
    headers: &reqwest::header::HeaderMap,
) -> Result<Vec<(String, String)>, TransferError> {
    let mut out = Vec::new();
    for (name, value) in headers {
        let name = name.as_str().to_ascii_lowercase();
        if !keeps_header(&name) {
            continue;
        }
        let value = value.to_str().map_err(|_| TransferError::MetadataInvalid {
            key: key.to_string(),
            detail: format!("{name} is not a valid header value"),
        })?;
        if value.len() > MAX_HEADER_VALUE_BYTES {
            return Err(TransferError::MetadataInvalid {
                key: key.to_string(),
                detail: format!("{name} is too large"),
            });
        }
        out.push((name, value.to_string()));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Typed transfer failure. Never carries a URL or a credential.
#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error("object store {op} failed with status {status}")]
    Store { op: &'static str, status: u16 },
    #[error("object store transport failed during {op}")]
    Transport { op: &'static str },
    #[error("source object {key} is missing")]
    MissingSource { key: String },
    #[error("object {key} size mismatch: expected {expected}, got {actual}")]
    SizeMismatch {
        key: String,
        expected: u64,
        actual: u64,
    },
    #[error("object {key} sha256 mismatch: expected {expected}, got {actual}")]
    Sha256Mismatch {
        key: String,
        expected: String,
        actual: String,
    },
    #[error("object {key} metadata mismatch: {detail}")]
    MetadataMismatch { key: String, detail: String },
    #[error("object {key} metadata cannot be represented: {detail}")]
    MetadataInvalid { key: String, detail: String },
    #[error("object {key} is {size} bytes; the export supports at most 5 GiB per object")]
    TooLarge { key: String, size: u64 },
    #[error("object {key} exceeds the {limit}-byte read limit")]
    ReadLimit { key: String, limit: u64 },
    #[error("listing {prefix} failed: {detail}")]
    Listing { prefix: String, detail: String },
    #[error("local export spool failed: {detail}")]
    Spool { detail: String },
}

impl TransferError {
    /// A store outage is retryable; every other variant is a data mismatch
    /// that must fail the export.
    pub fn is_store_failure(&self) -> bool {
        matches!(
            self,
            TransferError::Store { .. }
                | TransferError::Transport { .. }
                | TransferError::Spool { .. }
                | TransferError::Listing { .. }
        )
    }
}

/// The source/destination plane. S3 in production; an in-memory store keeps
/// the same contract in unit tests (headers included).
#[derive(Debug, Clone)]
pub struct TransferStore {
    locator: StoreLocator,
    backend: Backend,
}

#[derive(Debug, Clone)]
enum Backend {
    S3 {
        bucket: std::sync::Arc<Bucket>,
        creds: std::sync::Arc<Credentials>,
    },
    #[cfg(test)]
    Memory(std::sync::Arc<std::sync::Mutex<MemoryState>>),
}

#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct MemoryState {
    pub(crate) objects: BTreeMap<String, (Vec<u8>, BTreeMap<String, String>)>,
    /// Keys whose next PUT fails (crash-resume tests).
    pub(crate) fail_puts: BTreeSet<String>,
    /// Drop `x-amz-meta-*` from stored objects (metadata-loss tests).
    pub(crate) drop_metadata: bool,
    /// Successful PUTs, so a replay can prove it wrote nothing.
    pub(crate) puts: u64,
}

impl TransferStore {
    pub fn new(locator: StoreLocator, keys: Keys) -> anyhow::Result<Self> {
        let endpoint: reqwest::Url = locator
            .endpoint
            .parse()
            .with_context(|| format!("object store endpoint is not a URL: {}", locator.endpoint))?;
        let bucket = Bucket::new(
            endpoint,
            UrlStyle::Path,
            locator.bucket.clone(),
            locator.region.clone(),
        )
        .context("object store bucket handle")?;
        let creds = match &keys.session_token {
            Some(token) => Credentials::new_with_token(
                keys.access_key_id.clone(),
                keys.secret_access_key.clone(),
                token.clone(),
            ),
            None => Credentials::new(keys.access_key_id.clone(), keys.secret_access_key.clone()),
        };
        Ok(Self {
            locator,
            backend: Backend::S3 {
                bucket: std::sync::Arc::new(bucket),
                creds: std::sync::Arc::new(creds),
            },
        })
    }

    #[cfg(test)]
    pub(crate) fn memory(locator: StoreLocator) -> Self {
        Self {
            locator,
            backend: Backend::Memory(std::sync::Arc::new(std::sync::Mutex::new(
                MemoryState::default(),
            ))),
        }
    }

    pub fn locator(&self) -> &StoreLocator {
        &self.locator
    }

    #[cfg(test)]
    pub(crate) fn put_count(&self) -> u64 {
        match &self.backend {
            Backend::Memory(state) => state.lock().expect("memory store").puts,
            Backend::S3 { .. } => 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn memory_state(&self) -> std::sync::Arc<std::sync::Mutex<MemoryState>> {
        match &self.backend {
            Backend::Memory(state) => state.clone(),
            Backend::S3 { .. } => panic!("not a memory store"),
        }
    }

    /// Every object under `prefix`, paged until the store stops truncating.
    pub async fn list(&self, prefix: &str) -> Result<Vec<String>, TransferError> {
        match &self.backend {
            Backend::S3 { bucket, creds } => {
                let mut out = Vec::new();
                let mut token: Option<String> = None;
                loop {
                    let mut action = bucket.list_objects_v2(Some(creds));
                    action.with_prefix(prefix.to_string());
                    action.with_max_keys(1000);
                    if let Some(token) = token.as_deref() {
                        action.with_continuation_token(token.to_string());
                    }
                    let url = action.sign(SIGN_TTL);
                    let resp = client()
                        .get(url)
                        .timeout(Duration::from_secs(60))
                        .send()
                        .await
                        .map_err(|_| TransferError::Transport { op: "list" })?;
                    if !resp.status().is_success() {
                        return Err(TransferError::Store {
                            op: "list",
                            status: resp.status().as_u16(),
                        });
                    }
                    let body = read_bounded(resp, MAX_LIST_BODY, prefix).await?;
                    let text = String::from_utf8(body).map_err(|_| TransferError::Listing {
                        prefix: prefix.to_string(),
                        detail: "listing is not UTF-8".into(),
                    })?;
                    let mut parsed = rusty_s3::actions::ListObjectsV2::parse_response(&text)
                        .map_err(|_| TransferError::Listing {
                            prefix: prefix.to_string(),
                            detail: "listing XML did not parse".into(),
                        })?;
                    for object in std::mem::take(&mut parsed.contents) {
                        out.push(object.key);
                    }
                    token = parsed.next_continuation_token;
                    if token.is_none() {
                        break;
                    }
                }
                Ok(out)
            }
            #[cfg(test)]
            Backend::Memory(state) => {
                let state = state.lock().expect("memory store");
                Ok(state
                    .objects
                    .keys()
                    .filter(|key| key.starts_with(prefix))
                    .cloned()
                    .collect())
            }
        }
    }

    /// Read one small object into memory with a hard cap: the manifest,
    /// project document and owner records. Everything else is spooled.
    pub async fn fetch_bounded(
        &self,
        key: &str,
        limit: usize,
    ) -> Result<(Vec<u8>, Fetched), TransferError> {
        let limit_u64 = u64::try_from(limit).unwrap_or(u64::MAX);
        let path = spool_path(key);
        let fetched = self.fetch_to_file_inner(key, &path, limit_u64).await?;
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|_| TransferError::Spool {
                detail: "cannot read a bounded spool file".into(),
            })?;
        let _ = tokio::fs::remove_file(&path).await;
        Ok((bytes, fetched))
    }

    /// Read one bounded object into memory without a temporary file. Used by
    /// the native pin for protected source documents so plaintext fleet/deploy
    /// values never reach a spool file.
    pub async fn fetch_bounded_memory(
        &self,
        key: &str,
        limit: usize,
    ) -> Result<(Vec<u8>, Fetched), TransferError> {
        let limit_u64 = u64::try_from(limit).unwrap_or(u64::MAX);
        match &self.backend {
            Backend::S3 { bucket, creds } => {
                let url = bucket.get_object(Some(creds), key).sign(SIGN_TTL);
                let resp = client()
                    .get(url)
                    .timeout(Duration::from_secs(1800))
                    .send()
                    .await
                    .map_err(|_| TransferError::Transport { op: "get" })?;
                if resp.status() == reqwest::StatusCode::NOT_FOUND {
                    return Err(TransferError::MissingSource {
                        key: key.to_string(),
                    });
                }
                if !resp.status().is_success() {
                    return Err(TransferError::Store {
                        op: "get",
                        status: resp.status().as_u16(),
                    });
                }
                let headers = kept_headers(key, resp.headers())?;
                let announced = resp
                    .headers()
                    .get(reqwest::header::CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok());
                if announced.is_some_and(|n| n > limit_u64) {
                    return Err(TransferError::ReadLimit {
                        key: key.to_string(),
                        limit: limit_u64,
                    });
                }
                let mut bytes = Vec::new();
                let mut hasher = Sha256::new();
                let mut size = 0_u64;
                let mut stream = resp.bytes_stream();
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.map_err(|_| TransferError::Transport { op: "get" })?;
                    size = size.saturating_add(chunk.len() as u64);
                    if size > limit_u64 {
                        return Err(TransferError::ReadLimit {
                            key: key.to_string(),
                            limit: limit_u64,
                        });
                    }
                    hasher.update(&chunk);
                    bytes.extend_from_slice(&chunk);
                }
                if let Some(announced) = announced {
                    if announced != size {
                        return Err(TransferError::SizeMismatch {
                            key: key.to_string(),
                            expected: announced,
                            actual: size,
                        });
                    }
                }
                Ok((
                    bytes,
                    Fetched {
                        size,
                        sha256: hex_digest(hasher),
                        headers,
                    },
                ))
            }
            #[cfg(test)]
            Backend::Memory(state) => {
                let (bytes, headers) = {
                    let state = state.lock().expect("memory store");
                    let Some((bytes, headers)) = state.objects.get(key) else {
                        return Err(TransferError::MissingSource {
                            key: key.to_string(),
                        });
                    };
                    (bytes.clone(), headers.clone())
                };
                if bytes.len() as u64 > limit_u64 {
                    return Err(TransferError::ReadLimit {
                        key: key.to_string(),
                        limit: limit_u64,
                    });
                }
                let headers: Vec<(String, String)> = headers.into_iter().collect();
                let size = bytes.len() as u64;
                let sha256 = sha256_hex(&bytes);
                Ok((
                    bytes,
                    Fetched {
                        size,
                        sha256,
                        headers,
                    },
                ))
            }
        }
    }

    /// Stream one object to `dest` while hashing it; returns the digest,
    /// size and kept metadata headers.
    pub async fn fetch_to_file(&self, key: &str, dest: &Path) -> Result<Fetched, TransferError> {
        self.fetch_to_file_inner(key, dest, u64::MAX).await
    }

    async fn fetch_to_file_inner(
        &self,
        key: &str,
        dest: &Path,
        limit: u64,
    ) -> Result<Fetched, TransferError> {
        match &self.backend {
            Backend::S3 { bucket, creds } => {
                let url = bucket.get_object(Some(creds), key).sign(SIGN_TTL);
                let resp = client()
                    .get(url)
                    .timeout(Duration::from_secs(1800))
                    .send()
                    .await
                    .map_err(|_| TransferError::Transport { op: "get" })?;
                if resp.status() == reqwest::StatusCode::NOT_FOUND {
                    return Err(TransferError::MissingSource {
                        key: key.to_string(),
                    });
                }
                if !resp.status().is_success() {
                    return Err(TransferError::Store {
                        op: "get",
                        status: resp.status().as_u16(),
                    });
                }
                let headers = kept_headers(key, resp.headers())?;
                let announced = resp
                    .headers()
                    .get(reqwest::header::CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok());
                if announced.is_some_and(|n| n > limit) {
                    return Err(TransferError::ReadLimit {
                        key: key.to_string(),
                        limit,
                    });
                }
                let mut file =
                    tokio::fs::File::create(dest)
                        .await
                        .map_err(|_| TransferError::Spool {
                            detail: "cannot create a spool file".into(),
                        })?;
                let mut hasher = Sha256::new();
                let mut size = 0_u64;
                let mut stream = resp.bytes_stream();
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.map_err(|_| TransferError::Transport { op: "get" })?;
                    size = size.saturating_add(chunk.len() as u64);
                    if size > limit {
                        return Err(TransferError::ReadLimit {
                            key: key.to_string(),
                            limit,
                        });
                    }
                    hasher.update(&chunk);
                    file.write_all(&chunk)
                        .await
                        .map_err(|_| TransferError::Spool {
                            detail: "cannot write a spool file".into(),
                        })?;
                }
                file.flush().await.map_err(|_| TransferError::Spool {
                    detail: "cannot flush a spool file".into(),
                })?;
                if let Some(announced) = announced {
                    if announced != size {
                        return Err(TransferError::SizeMismatch {
                            key: key.to_string(),
                            expected: announced,
                            actual: size,
                        });
                    }
                }
                Ok(Fetched {
                    size,
                    sha256: hex_digest(hasher),
                    headers,
                })
            }
            #[cfg(test)]
            Backend::Memory(state) => {
                // Copy out of the map so no guard is held across the spool
                // await below.
                let (bytes, headers) = {
                    let state = state.lock().expect("memory store");
                    let Some((bytes, headers)) = state.objects.get(key) else {
                        return Err(TransferError::MissingSource {
                            key: key.to_string(),
                        });
                    };
                    (bytes.clone(), headers.clone())
                };
                if bytes.len() as u64 > limit {
                    return Err(TransferError::ReadLimit {
                        key: key.to_string(),
                        limit,
                    });
                }
                tokio::fs::write(dest, &bytes)
                    .await
                    .map_err(|_| TransferError::Spool {
                        detail: "cannot write a spool file".into(),
                    })?;
                Ok(Fetched {
                    size: bytes.len() as u64,
                    sha256: sha256_hex(&bytes),
                    headers: headers
                        .iter()
                        .map(|(name, value)| (name.clone(), value.clone()))
                        .collect(),
                })
            }
        }
    }

    /// Upload one spooled object with its metadata headers, signed together
    /// with the request so the store stores exactly what was signed.
    pub async fn put_file(
        &self,
        key: &str,
        path: &Path,
        size: u64,
        headers: &[(String, String)],
    ) -> Result<(), TransferError> {
        if size > MAX_PUT_BYTES {
            return Err(TransferError::TooLarge {
                key: key.to_string(),
                size,
            });
        }
        for (name, value) in headers {
            if name.eq_ignore_ascii_case("content-length")
                || name.eq_ignore_ascii_case("host")
                || name.eq_ignore_ascii_case("authorization")
            {
                return Err(TransferError::MetadataInvalid {
                    key: key.to_string(),
                    detail: format!("{name} is not transferable metadata"),
                });
            }
            if value.len() > MAX_HEADER_VALUE_BYTES {
                return Err(TransferError::MetadataInvalid {
                    key: key.to_string(),
                    detail: format!("{name} is too large"),
                });
            }
        }
        match &self.backend {
            Backend::S3 { bucket, creds } => {
                let mut action = bucket.put_object(Some(creds), key);
                for (name, value) in headers {
                    action.headers_mut().insert(name.clone(), value.clone());
                }
                let url = action.sign(SIGN_TTL);
                let file = tokio::fs::File::open(path)
                    .await
                    .map_err(|_| TransferError::Spool {
                        detail: "cannot open the spool file to upload".into(),
                    })?;
                let body = reqwest::Body::wrap_stream(FileChunks { file });
                let mut request = client()
                    .put(url)
                    .timeout(Duration::from_secs(1800))
                    .header(reqwest::header::CONTENT_LENGTH, size)
                    .body(body);
                for (name, value) in headers {
                    request = request.header(name.as_str(), value.as_str());
                }
                let resp = request
                    .send()
                    .await
                    .map_err(|_| TransferError::Transport { op: "put" })?;
                if !resp.status().is_success() {
                    return Err(TransferError::Store {
                        op: "put",
                        status: resp.status().as_u16(),
                    });
                }
                Ok(())
            }
            #[cfg(test)]
            Backend::Memory(state) => {
                let bytes = tokio::fs::read(path)
                    .await
                    .map_err(|_| TransferError::Spool {
                        detail: "cannot read the spool file to upload".into(),
                    })?;
                let mut state = state.lock().expect("memory store");
                if state.fail_puts.remove(key) {
                    return Err(TransferError::Store {
                        op: "put",
                        status: 500,
                    });
                }
                let mut map: BTreeMap<String, String> = headers
                    .iter()
                    .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
                    .collect();
                if state.drop_metadata {
                    map.retain(|name, _| !name.starts_with("x-amz-meta-"));
                }
                state.objects.insert(key.to_string(), (bytes, map));
                state.puts += 1;
                Ok(())
            }
        }
    }

    /// Write one generated object, then read it back and verify it.
    pub async fn put_bytes(
        &self,
        key: &str,
        bytes: &[u8],
        headers: &[(String, String)],
    ) -> Result<Fetched, TransferError> {
        let path = spool_path(key);
        tokio::fs::write(&path, bytes)
            .await
            .map_err(|_| TransferError::Spool {
                detail: "cannot write a generated object".into(),
            })?;
        let expected = Fetched {
            size: bytes.len() as u64,
            sha256: sha256_hex(bytes),
            headers: headers.to_vec(),
        };
        self.put_file(key, &path, expected.size, headers).await?;
        self.verify(key, &expected).await?;
        let _ = tokio::fs::remove_file(&path).await;
        Ok(expected)
    }

    /// Read the destination object back and prove it is byte-identical
    /// (size + SHA-256) with every preserved header.
    pub async fn verify(&self, key: &str, expected: &Fetched) -> Result<(), TransferError> {
        match &self.backend {
            Backend::S3 { bucket, creds } => {
                let url = bucket.get_object(Some(creds), key).sign(SIGN_TTL);
                let resp = client()
                    .get(url)
                    .timeout(Duration::from_secs(1800))
                    .send()
                    .await
                    .map_err(|_| TransferError::Transport { op: "verify" })?;
                if !resp.status().is_success() {
                    return Err(TransferError::Store {
                        op: "verify",
                        status: resp.status().as_u16(),
                    });
                }
                let got_headers = kept_headers(key, resp.headers())?;
                let mut hasher = Sha256::new();
                let mut size = 0_u64;
                let mut stream = resp.bytes_stream();
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.map_err(|_| TransferError::Transport { op: "verify" })?;
                    size = size.saturating_add(chunk.len() as u64);
                    hasher.update(&chunk);
                }
                compare_fetched(key, expected, size, hex_digest(hasher), &got_headers)
            }
            #[cfg(test)]
            Backend::Memory(state) => {
                let state = state.lock().expect("memory store");
                let Some((bytes, headers)) = state.objects.get(key) else {
                    return Err(TransferError::Store {
                        op: "verify",
                        status: 404,
                    });
                };
                let headers: Vec<(String, String)> = headers
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect();
                compare_fetched(
                    key,
                    expected,
                    bytes.len() as u64,
                    sha256_hex(bytes),
                    &headers,
                )
            }
        }
    }

    /// True when the object exists (used by the resume planner). A store
    /// failure is an error, never `false`.
    pub async fn exists(&self, key: &str) -> Result<bool, TransferError> {
        match self.fetch_bounded(key, 1).await {
            Ok(_) => Ok(true),
            Err(TransferError::MissingSource { .. }) => Ok(false),
            Err(TransferError::ReadLimit { .. }) => Ok(true),
            Err(error) => Err(error),
        }
    }
}

fn compare_fetched(
    key: &str,
    expected: &Fetched,
    size: u64,
    sha256: String,
    got_headers: &[(String, String)],
) -> Result<(), TransferError> {
    if size != expected.size {
        return Err(TransferError::SizeMismatch {
            key: key.to_string(),
            expected: expected.size,
            actual: size,
        });
    }
    if sha256 != expected.sha256 {
        return Err(TransferError::Sha256Mismatch {
            key: key.to_string(),
            expected: expected.sha256.clone(),
            actual: sha256,
        });
    }
    let want = header_map(&expected.headers);
    let got = header_map(got_headers);
    for (name, value) in &want {
        match got.get(name) {
            Some(actual) if actual == value => {}
            Some(actual) => {
                return Err(TransferError::MetadataMismatch {
                    key: key.to_string(),
                    detail: format!("{name}: expected {value:?}, got {actual:?}"),
                })
            }
            None => {
                return Err(TransferError::MetadataMismatch {
                    key: key.to_string(),
                    detail: format!("{name} is missing"),
                })
            }
        }
    }
    for name in got.keys() {
        if name.starts_with("x-amz-meta-") && !want.contains_key(name) {
            return Err(TransferError::MetadataMismatch {
                key: key.to_string(),
                detail: format!("unexpected metadata {name}"),
            });
        }
    }
    Ok(())
}

fn hex_digest(hasher: Sha256) -> String {
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Read a response body with a hard cap (listing pages only).
async fn read_bounded(
    resp: reqwest::Response,
    limit: usize,
    prefix: &str,
) -> Result<Vec<u8>, TransferError> {
    let announced = resp
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if announced.is_some_and(|n| n > limit as u64) {
        return Err(TransferError::Listing {
            prefix: prefix.to_string(),
            detail: "listing page is larger than the export accepts".into(),
        });
    }
    let mut body = Vec::with_capacity(announced.unwrap_or(0).min(limit as u64) as usize);
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| TransferError::Transport { op: "list" })?;
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(TransferError::Listing {
                prefix: prefix.to_string(),
                detail: "listing page is larger than the export accepts".into(),
            });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn spool_path(key: &str) -> std::path::PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let name = key
        .rsplit('/')
        .next()
        .unwrap_or("object")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .take(64)
        .collect::<String>();
    std::env::temp_dir().join(format!(
        "outer-export-{}-{stamp}-{name}",
        std::process::id()
    ))
}

/// Stream a file as a reqwest body without buffering it.
struct FileChunks {
    file: tokio::fs::File,
}

impl futures::Stream for FileChunks {
    type Item = Result<bytes::Bytes, std::io::Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use futures::Future as _;
        let mut buf = [0_u8; 32 * 1024];
        let mut read = std::pin::pin!(self.file.read(&mut buf));
        match read.as_mut().poll(cx) {
            std::task::Poll::Ready(Ok(0)) => std::task::Poll::Ready(None),
            std::task::Poll::Ready(Ok(n)) => {
                std::task::Poll::Ready(Some(Ok(bytes::Bytes::copy_from_slice(&buf[..n]))))
            }
            std::task::Poll::Ready(Err(error)) => {
                let error = std::io::Error::other(error);
                std::task::Poll::Ready(Some(Err(error)))
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn locator(bucket: &str) -> StoreLocator {
        StoreLocator {
            endpoint: "http://127.0.0.1:9000".to_string(),
            bucket: bucket.to_string(),
            region: "auto".to_string(),
        }
    }

    #[tokio::test]
    async fn memory_store_preserves_headers_and_verifies() {
        let store = TransferStore::memory(locator("artifacts"));
        let headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("x-amz-meta-owner".to_string(), "cello".to_string()),
        ];
        let fetched = store
            .put_bytes("root/fleets/app/cells/c/ltx/x", b"body", &headers)
            .await
            .unwrap();
        assert_eq!(fetched.size, 4);
        store
            .verify("root/fleets/app/cells/c/ltx/x", &fetched)
            .await
            .unwrap();
        assert!(store.exists("root/fleets/app/cells/c/ltx/x").await.unwrap());
        assert!(!store.exists("root/missing").await.unwrap());
        assert_eq!(
            store.list("root/").await.unwrap(),
            vec!["root/fleets/app/cells/c/ltx/x".to_string()]
        );
    }

    #[tokio::test]
    async fn metadata_loss_is_a_typed_refusal() {
        let store = TransferStore::memory(locator("artifacts"));
        store.memory_state().lock().unwrap().drop_metadata = true;
        let headers = vec![
            (
                "content-type".to_string(),
                "application/octet-stream".to_string(),
            ),
            ("x-amz-meta-owner".to_string(), "cello".to_string()),
        ];
        let err = store
            .put_bytes("root/object", b"body", &headers)
            .await
            .unwrap_err();
        assert!(matches!(err, TransferError::MetadataMismatch { .. }));
    }

    #[tokio::test]
    async fn a_failed_put_is_not_retried_implicitly() {
        let store = TransferStore::memory(locator("artifacts"));
        store
            .memory_state()
            .lock()
            .unwrap()
            .fail_puts
            .insert("root/object".to_string());
        let headers = vec![("content-type".to_string(), "text/plain".to_string())];
        assert!(matches!(
            store.put_bytes("root/object", b"x", &headers).await,
            Err(TransferError::Store { .. })
        ));
        // The second attempt succeeds.
        store
            .put_bytes("root/object", b"x", &headers)
            .await
            .unwrap();
    }
}
