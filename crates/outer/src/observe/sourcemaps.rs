//! Per-deploy Worker source maps for error symbolication.
//!
//! The deploy passes `--sourcemap <path>` to `cello deploy` (the fork writes
//! the bundled Worker's external map, or the `no_bundle` entry's sibling
//! map, with project-root-relative sources; the deployed bytes are identical
//! with or without it). What cello wrote lands under
//! `maps/<slug>/<sha>/worker.js.map` next to a `manifest.json`, so app
//! delete/rename carry the maps with no extra path, and retention follows
//! the deploy rows: after a successful deploy, sha dirs outside the recent
//! history are pruned.
//!
//! Client (browser) maps ride the deploy root instead: the template build
//! emits `*.map` next to the hashed assets, and the deploy step collects
//! them before the upload, deletes the originals so cello can never upload
//! or serve them, and stores them per deploy sha under
//! `maps/<slug>/<sha>/client/` with a `client.json` manifest (served JS
//! path without its `.map` suffix to stored map path). Browser frames map
//! at read time against the newest successful deploy at or before the
//! frame's timestamp, exactly like the Worker map, and anything without a
//! map renders raw.
//!
//! With `build.sourcemap: 'hidden'` there is no sourceMappingURL comment,
//! so deleting the maps breaks nothing served; non-hidden external maps
//! lose devtools resolution when deleted (accepted tradeoff, documented:
//! maps must never be servable).
//!
//! Grouping is untouched: fingerprints still hash the raw frames, so an
//! issue may span deploys whose minified names shifted — each frame maps
//! against the newest successful deploy at or before the frame's timestamp
//! at read time, and anything without a map renders raw. Symbolication is
//! best-effort by contract: a missing manifest, a bad map, or an unknown
//! deploy leaves the raw positions the flush stored — the read never fails
//! for symbolication.
//!
//! Only the Worker bundle maps: workerd reports the entry bare
//! (`worker.js`, the fork's `index.js` module name), so only frames naming
//! exactly those files are attempted. Python `File ...` frames, `node:`
//! internals, and unknown bare names never reach a map: the token lookup is
//! positional, so anything else would map to a wrong position.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

/// Maps live beside fleet state, one sha dir per deploy.
pub const MAPS_DIR: &str = "maps";
/// `maps/<slug>/<sha>/manifest.json`: which map belongs to the bundle.
const MANIFEST_FILE: &str = "manifest.json";
/// `maps/<slug>/<sha>/worker.js.map`: the Worker bundle's map.
pub const WORKER_MAP_FILE: &str = "worker.js.map";
/// `maps/<slug>/<sha>/client/`: one deploy's client maps, stored under
/// their sanitized deploy-root-relative paths.
pub const CLIENT_MAPS_DIR: &str = "client";
/// `maps/<slug>/<sha>/client.json`: served JS path to stored map path, as
/// a flat JSON object (see [`ClientManifest`]).
pub const CLIENT_MANIFEST_FILE: &str = "client.json";
/// At most this many client maps per deploy: a hashed client build emits
/// one map per asset, and a corrupt build emitting thousands must not blow
/// the deploy's memory or the maps dir. Extras still leave the deploy root
/// (never uploaded) but are not stored; the journal names the truncation.
pub const MAX_CLIENT_MAPS: usize = 50;
/// One map file is telemetry-scale, not bundle-scale: refuse anything bigger
/// (a corrupt or hostile map must not blow the read path's memory). Matches
/// the fork's own 64 MiB ceiling from below: cello never writes more.
pub const MAX_MAP_BYTES: u64 = 8 * 1024 * 1024;
/// Deploy sha dirs kept per app besides the just-finished one. Occurrences
/// older than this still render — with their raw, unsymbolicated stacks.
pub const KEEP_DEPLOY_SHAS: usize = 10;

/// The Worker bundle's report names: the pre-rename runtime serves the entry as
/// `worker.js`, Cello as its `index.js` module name — workerd
/// prints the entry bare in both cases, never an app path. Only these two
/// names map:
/// the token lookup is purely positional (greatest-lower-bound), so any
/// other bare frame (`node:events:1:1`, a stray `events:1:1`) would map to
/// an unrelated app position instead of missing. Unknown names render raw.
const BUNDLE_FILES: &[&str] = &["worker.js", "index.js"];

fn is_bundle_file(file: &str) -> bool {
    BUNDLE_FILES.contains(&file)
}

/// What `maps/<slug>/<sha>/manifest.json` records: the Worker bundle's map,
/// relative to the sha dir.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MapManifest {
    /// Stored map path for the Worker bundle, relative to the sha dir.
    #[serde(default)]
    pub worker: Option<String>,
}

/// What `maps/<slug>/<sha>/client.json` records: served JS path (the map's
/// deploy-root-relative path minus its `.map` suffix, e.g.
/// `assets/index-abc.js`) to stored map path relative to the sha dir (e.g.
/// `client/assets/index-abc.js.map`). Flat, so a reader resolves a frame's
/// file key with one lookup; keys are sanitized at collect time and
/// re-checked at read time, so a crafted manifest can only miss, never
/// escape the sha dir.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientManifest {
    /// Served JS path to stored map path, both relative, no `..`.
    #[serde(flatten)]
    pub maps: HashMap<String, String>,
}

/// The maps root for one app. Slugs are `[a-z0-9-]`, so the join cannot
/// escape `MAPS_DIR`; a crafted slug never reaches this from outside the
/// deploy path, which takes it from the app row.
pub fn app_maps_dir(data_dir: &Path, slug: &str) -> PathBuf {
    data_dir.join(MAPS_DIR).join(slug)
}

/// Deploy shas are git shas; a sha that is not hex would escape the maps dir.
pub fn is_key_sha(sha: &str) -> bool {
    !sha.is_empty() && sha.len() <= 64 && sha.chars().all(|c| c.is_ascii_hexdigit())
}

/// Newest-first deploy shas for one app, for the read-time join of a frame
/// timestamp to its deploy's maps: every successful deploy, plus the live
/// one when it is not successful. An upload-first deploy whose migrate step
/// fails still serves the new version (`last_deploy_sha` moves exactly as
/// on success while the row stays `failed`), so excluding it would map the
/// live version's frames against the previous deploy's map — wrong
/// positions, not just raw ones.
pub async fn deploy_shas(pool: &SqlitePool, app_id: &str) -> Vec<(String, i64)> {
    let mut shas: Vec<(String, i64)> = sqlx::query_as::<_, (String, i64)>(
        "SELECT sha, created_at FROM deploy WHERE app_id = ?1 AND status = 'success' \
         ORDER BY created_at DESC, sha DESC LIMIT ?2",
    )
    .bind(app_id)
    .bind((KEEP_DEPLOY_SHAS + 1) as i64)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let live: Option<(String, i64)> = sqlx::query_as(
        "SELECT d.sha, d.created_at FROM deploy d JOIN app a ON a.id = d.app_id \
         WHERE d.app_id = ?1 AND d.sha = a.last_deploy_sha AND d.status != 'success' \
         ORDER BY d.created_at DESC LIMIT 1",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    if let Some((sha, created_at)) = live {
        if !shas.iter().any(|(s, _)| s == &sha) {
            shas.push((sha, created_at));
            shas.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
        }
    }
    shas
}

/// The newest successful deploy at or before `ts_secs` (unix seconds, the
/// `app_log` unit; `created_at` is unix millis). `None` means no deploy
/// predates the frame, so it renders raw.
pub fn sha_for_ts(shas: &[(String, i64)], ts_secs: i64) -> Option<&str> {
    shas.iter()
        .filter(|(_, created_at)| created_at.saturating_div(1000) <= ts_secs)
        .max_by_key(|(_, created_at)| *created_at)
        .map(|(sha, _)| sha.as_str())
}

/// What the deploy's temp map path held when the upload finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MapRead {
    /// Nothing there: cello had nothing to map (asset-only or Python
    /// projects, and entries without a sibling map — cello warns and writes
    /// nothing), or the file vanished. Not an error: there is simply no map.
    Absent,
    /// A map, but over [`MAX_MAP_BYTES`]: refused before parsing, so a
    /// corrupt or hostile map cannot blow the read path's memory.
    OverCap,
    /// Map bytes to validate and store.
    Found(Vec<u8>),
}

/// Read one temp map the deploy step passed `--sourcemap`: the worktree
/// belongs to the app uid, which can replace the path while cello runs, so
/// the open refuses symlinks (`O_NOFOLLOW`), refuses non-regular files
/// (FIFOs would block the deploy; directories, sockets and devices are not
/// maps), and reads at most [`MAX_MAP_BYTES`] + 1 (over-cap surfaces as
/// [`MapRead::OverCap` instead of truncating into a corrupt map). The
/// validation and the open cannot be pried apart by a path swap: a single
/// `O_NOFOLLOW` open plus an `fstat` file-type check, no name re-lookup.
pub async fn read_map_file(path: &Path) -> MapRead {
    use std::os::unix::fs::OpenOptionsExt;
    let open = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    let file = match open {
        Ok(file) => file,
        Err(_) => return MapRead::Absent,
    };
    // `fstat`, not a name re-lookup: what was opened is what is checked, so
    // a path swap between the check and the read cannot smuggle a FIFO or
    // a symlink past. `O_NOFOLLOW` already refused symlinks at open.
    let is_regular = match file.metadata() {
        Ok(meta) => meta.file_type().is_file(),
        Err(_) => return MapRead::Absent,
    };
    if !is_regular {
        return MapRead::Absent;
    }
    let mut buf = Vec::new();
    // `O_NONBLOCK` on a regular file reads normally; on a FIFO it errors
    // instead of blocking the deploy, which lands here as absent. One byte
    // past the cap distinguishes over-cap from exactly-at-cap without ever
    // holding more.
    use tokio::io::AsyncReadExt as _;
    let capped = match tokio::fs::File::from_std(file)
        .take(MAX_MAP_BYTES + 1)
        .read_to_end(&mut buf)
        .await
    {
        Ok(n) => n as u64,
        Err(_) => return MapRead::Absent,
    };
    if buf.is_empty() {
        return MapRead::Absent;
    }
    if capped > MAX_MAP_BYTES {
        return MapRead::OverCap;
    }
    MapRead::Found(buf)
}

/// Store one deploy's Worker map: validates the sha and the size, writes
/// `worker.js.map` plus the manifest, then prunes sha dirs outside `keep`.
/// Never fails the deploy: every refusal returns a note for the journal,
/// and the deploy already succeeded.
pub async fn store_worker_map(
    data_dir: &Path,
    slug: &str,
    sha: &str,
    read: MapRead,
    keep: &[(String, i64)],
) -> String {
    let bytes = match read {
        MapRead::Absent => {
            return "sourcemaps: no worker map (cello had nothing to map)".to_string();
        }
        MapRead::OverCap => {
            return "sourcemaps: skipped storing the worker map (over the size cap)".to_string();
        }
        MapRead::Found(bytes) => bytes,
    };
    if !is_key_sha(sha) {
        return "sourcemaps: skipped storing the worker map (bad deploy sha)".to_string();
    }
    if bytes.len() as u64 > MAX_MAP_BYTES {
        return "sourcemaps: skipped storing the worker map (over the size cap)".to_string();
    }
    if sourcemap::SourceMap::from_slice(&bytes).is_err() {
        return "sourcemaps: skipped storing the worker map (not a v3 source map)".to_string();
    }
    let dir = app_maps_dir(data_dir, slug).join(sha);
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        return format!("sourcemaps: skipped storing the worker map ({e})");
    }
    let manifest = MapManifest {
        worker: Some(WORKER_MAP_FILE.to_string()),
    };
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap_or_default();
    if tokio::fs::write(dir.join(WORKER_MAP_FILE), &bytes)
        .await
        .is_err()
        || tokio::fs::write(dir.join(MANIFEST_FILE), &manifest_bytes)
            .await
            .is_err()
    {
        return "sourcemaps: skipped storing the worker map (could not write it)".to_string();
    }
    prune_maps(&app_maps_dir(data_dir, slug), keep).await;
    "sourcemaps: stored the worker map".to_string()
}

/// Drop sha dirs outside `keep` (plus the manifest-less strays a crashed
/// deploy may leave). Whole dirs go, so a dropped sha's client assets and
/// `client.json` go with its Worker map. Best-effort: a leftover dir
/// renders those frames raw.
async fn prune_maps(maps: &Path, keep: &[(String, i64)]) {
    let Ok(mut entries) = tokio::fs::read_dir(maps).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        let wanted = is_key_sha(&name) && keep.iter().any(|(sha, _)| sha == &name);
        if !wanted {
            let _ = tokio::fs::remove_dir_all(entry.path()).await;
        }
    }
}

/// One deploy-root-relative path with only portable segments: rejects
/// absolute paths, empty segments, `.` and `..`, so a stored or manifest
/// path can never escape its dir when joined. Non-UTF-8 names refuse: the
/// manifest is JSON, so they could never be keyed anyway.
fn portable_rel_string(rel: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            std::path::Component::Normal(part) => parts.push(part.to_str()?),
            _ => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// Re-check one stored or manifest path at read/store time: the same
/// portability rule as `portable_rel_string`, on the already-joined
/// slash form.
fn clean_client_rel(rel: &str) -> Option<String> {
    if rel.is_empty() || rel.starts_with('/') {
        return None;
    }
    let mut parts = Vec::new();
    for part in rel.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        parts.push(part);
    }
    Some(parts.join("/"))
}

/// The manifest's served-JS key for one stored map path: the map's
/// deploy-root-relative path minus its `.map` suffix (browser frames name
/// the JS, never the map).
fn client_js_key(map_rel: &str) -> Option<String> {
    let js = map_rel.strip_suffix(".map")?;
    if js.is_empty() {
        return None;
    }
    Some(js.to_string())
}

/// What [`collect_client_maps`] lifted out of the deploy root: staged map
/// bytes keyed by sanitized deploy-root-relative path, plus a journal note
/// when the walk itself had something to report (never a deploy failure).
pub struct ClientCollect {
    /// `(deploy-root-relative map path, map bytes)`, at most
    /// [`MAX_CLIENT_MAPS`] entries.
    pub staged: Vec<(String, Vec<u8>)>,
    /// One journal line when the walk truncated, left files behind, or
    /// could not read the root; `None` for the clean cases (maps staged,
    /// or simply no maps).
    pub note: Option<String>,
}

/// Collect the deploy root's client maps before the upload: walk for
/// `*.map` files without following symlinks, read each through
/// [`read_map_file`] (its size cap and no-follow open), stage the valid
/// ones (at most [`MAX_CLIENT_MAPS`]), then delete every regular map file
/// found so cello can never upload or serve one. Skips (never staged,
/// never deleted): symlinks, anything under a `node_modules/` path
/// segment, and non-regular files. Never fails: every refusal surfaces as
/// [`ClientCollect::note`].
pub async fn collect_client_maps(deploy_root: &Path) -> ClientCollect {
    let mut staged = Vec::new();
    let mut truncated = false;
    let mut leftovers = 0usize;
    let mut stack = vec![deploy_root.to_path_buf()];
    let mut readable = true;
    while let Some(dir) = stack.pop() {
        let mut entries = match tokio::fs::read_dir(&dir).await {
            Ok(entries) => entries,
            Err(_) => {
                if dir == deploy_root {
                    readable = false;
                }
                continue;
            }
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            let meta = match tokio::fs::symlink_metadata(&path).await {
                Ok(meta) => meta,
                Err(_) => continue,
            };
            // Never follow a link: a planted link is skipped whole, and
            // never descended into below.
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if path.file_name().is_some_and(|name| name == "node_modules") {
                    continue;
                }
                stack.push(path);
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            if !path.extension().is_some_and(|ext| ext == "map") {
                continue;
            }
            // Dependency maps stay out of the walk whole.
            let rel_path = match path.strip_prefix(deploy_root) {
                Ok(rel_path) => rel_path,
                Err(_) => continue,
            };
            if rel_path
                .components()
                .any(|c| c.as_os_str().to_str().is_some_and(|s| s == "node_modules"))
            {
                continue;
            }
            // Stage first, delete after: the read is what validates, and
            // the delete is what keeps the map out of the upload. Staging
            // needs a portable name, but deletion does not: even an
            // unstageable (non-UTF-8) map leaves the deploy root.
            let rel = portable_rel_string(rel_path);
            if staged.len() < MAX_CLIENT_MAPS || !truncated {
                if let Some(rel) = rel {
                    if let MapRead::Found(bytes) = read_map_file(&path).await {
                        if sourcemap::SourceMap::from_slice(&bytes).is_ok() {
                            if staged.len() < MAX_CLIENT_MAPS {
                                staged.push((rel, bytes));
                            } else {
                                truncated = true;
                            }
                        }
                    }
                }
            }
            if tokio::fs::remove_file(&path).await.is_err() {
                leftovers += 1;
            }
        }
    }
    let mut problems = Vec::new();
    if !readable {
        problems.push("could not read the deploy root".to_string());
    }
    if truncated {
        problems.push(format!(
            "kept {} client maps (over the file cap)",
            MAX_CLIENT_MAPS
        ));
    }
    if leftovers > 0 {
        problems.push(format!("{} map files left in the deploy root", leftovers));
    }
    let note = if problems.is_empty() {
        None
    } else {
        Some(format!(
            "sourcemaps: client map collection {}",
            problems.join("; ")
        ))
    };
    ClientCollect { staged, note }
}

/// Store one deploy's staged client maps: validates the sha and every
/// entry again (size, parse, sanitized relative path), writes
/// `client/<rel>` plus the `client.json` manifest, then prunes sha dirs
/// outside `keep` (whole dirs go, so their client assets go with them).
/// Never fails the deploy: every refusal returns a note
/// for the journal, and the deploy already succeeded.
pub async fn store_client_maps(
    data_dir: &Path,
    slug: &str,
    sha: &str,
    staged: Vec<(String, Vec<u8>)>,
    keep: &[(String, i64)],
) -> String {
    if staged.is_empty() {
        return "sourcemaps: no client maps in the deploy root".to_string();
    }
    if !is_key_sha(sha) {
        return "sourcemaps: skipped storing the client maps (bad deploy sha)".to_string();
    }
    let mut maps = HashMap::new();
    let mut writes: Vec<(String, Vec<u8>)> = Vec::new();
    for (rel, bytes) in &staged {
        let Some(rel) = clean_client_rel(rel) else {
            continue;
        };
        if bytes.len() as u64 > MAX_MAP_BYTES {
            continue;
        }
        if sourcemap::SourceMap::from_slice(bytes).is_err() {
            continue;
        }
        let Some(js) = client_js_key(&rel) else {
            continue;
        };
        maps.insert(js, format!("{}/{}", CLIENT_MAPS_DIR, rel));
        writes.push((rel, bytes.clone()));
    }
    if maps.is_empty() {
        return "sourcemaps: skipped storing the client maps (nothing valid to store)".to_string();
    }
    let dir = app_maps_dir(data_dir, slug).join(sha);
    let client_dir = dir.join(CLIENT_MAPS_DIR);
    if tokio::fs::create_dir_all(&client_dir).await.is_err() {
        return "sourcemaps: skipped storing the client maps (could not write them)".to_string();
    }
    for (rel, bytes) in &writes {
        let dest = client_dir.join(rel);
        if let Some(parent) = dest.parent() {
            if tokio::fs::create_dir_all(parent).await.is_err() {
                return "sourcemaps: skipped storing the client maps (could not write them)"
                    .to_string();
            }
        }
        if tokio::fs::write(&dest, bytes).await.is_err() {
            return "sourcemaps: skipped storing the client maps (could not write them)"
                .to_string();
        }
    }
    let manifest = ClientManifest { maps };
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap_or_default();
    if tokio::fs::write(dir.join(CLIENT_MANIFEST_FILE), &manifest_bytes)
        .await
        .is_err()
    {
        return "sourcemaps: skipped storing the client maps (could not write them)".to_string();
    }
    prune_maps(&app_maps_dir(data_dir, slug), keep).await;
    format!("sourcemaps: stored {} client maps", writes.len())
}

/// One deploy's client manifest, if the sha dir carries a parseable one.
/// `None` renders those frames raw.
pub fn load_client_manifest(data_dir: &Path, slug: &str, sha: &str) -> Option<ClientManifest> {
    if !is_key_sha(sha) {
        return None;
    }
    let bytes = std::fs::read(
        app_maps_dir(data_dir, slug)
            .join(sha)
            .join(CLIENT_MANIFEST_FILE),
    )
    .ok()?;
    if bytes.len() as u64 > MAX_MAP_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/// One parsed client map for a served JS path (no `.map` suffix, e.g.
/// `assets/index-abc.js`). `None` for a missing manifest, an unknown file
/// key, a manifest path that fails sanitation (a crafted manifest can only
/// miss, never escape the sha dir), or an oversize or broken map: those
/// frames render raw.
pub fn load_client_map(
    data_dir: &Path,
    slug: &str,
    sha: &str,
    js_key: &str,
) -> Option<sourcemap::SourceMap> {
    let manifest = load_client_manifest(data_dir, slug, sha)?;
    let rel = manifest.maps.get(js_key)?;
    let rel = clean_client_rel(rel)?;
    let rel = rel.strip_prefix(&format!("{}/", CLIENT_MAPS_DIR))?;
    if rel.is_empty() {
        return None;
    }
    let bytes = std::fs::read(
        app_maps_dir(data_dir, slug)
            .join(sha)
            .join(CLIENT_MAPS_DIR)
            .join(rel),
    )
    .ok()?;
    if bytes.len() as u64 > MAX_MAP_BYTES {
        return None;
    }
    sourcemap::SourceMap::from_slice(&bytes).ok()
}

/// One parsed map per sha dir that names a manifest worker map. `None` for
/// missing manifests, oversize or broken maps: those frames render raw.
pub fn load_worker_map(data_dir: &Path, slug: &str, sha: &str) -> Option<sourcemap::SourceMap> {
    if !is_key_sha(sha) {
        return None;
    }
    let dir = app_maps_dir(data_dir, slug).join(sha);
    let manifest_bytes = std::fs::read(dir.join(MANIFEST_FILE)).ok()?;
    let manifest: MapManifest = serde_json::from_slice(&manifest_bytes).ok()?;
    let rel = manifest.worker?;
    if rel.contains('/') || rel.contains('\\') || rel.is_empty() {
        return None;
    }
    let bytes = std::fs::read(dir.join(&rel)).ok()?;
    if bytes.len() as u64 > MAX_MAP_BYTES {
        return None;
    }
    sourcemap::SourceMap::from_slice(&bytes).ok()
}

/// One frame location split into file + 0-based line/col:
/// `worker.js:21:27` → `("worker.js", 20, 26)`. V8 prints 1-based positions.
/// `None` for anything that is not a mappable Worker frame: only the two
/// bundle names attempt a lookup, so `node:` internals, `file://` URLs,
/// paths with a directory, and unknown bare names never reach the map.
/// The allowlist is load-bearing, not just hygiene: the token lookup is
/// positional, so anything else would map to a wrong app position.
pub fn split_worker_location(location: &str) -> Option<(&str, u32, u32)> {
    let (head, col) = location.rsplit_once(':')?;
    let col: u32 = col.parse().ok()?;
    let (file, line) = head.rsplit_once(':')?;
    let line: u32 = line.parse().ok()?;
    if line == 0 || !is_bundle_file(file) {
        return None;
    }
    Some((file, line - 1, col.saturating_sub(1)))
}

/// The original position for one Worker frame location, or `None` when the
/// frame is not a bundle frame or the map has no token for it. The map
/// lookup is greatest-lower-bound, so a minified column still lands on its
/// token.
pub fn mapped_location(map: &sourcemap::SourceMap, location: &str) -> Option<String> {
    let (_, line, col) = split_worker_location(location)?;
    let token = map.lookup_token(line, col)?;
    let source = token.get_source()?;
    Some(format!(
        "{}:{}:{}",
        source,
        token.get_src_line() + 1,
        token.get_src_col() + 1
    ))
}

/// A V8 stack line with one location mapped in place by `map_location`:
/// the parenthesized form first (`at fn (loc)` maps the tail inside the
/// last parens), then the bare form (`at loc` at the line end, found as
/// the last whitespace-delimited token of the trimmed line). `None` when
/// the line carries no mappable location (plain log text, foreign frames),
/// so callers keep the raw line untouched. Trailing whitespace is
/// preserved byte-identically after the mapping.
fn map_frame_line(
    line: &str,
    mut map_location: impl FnMut(&str) -> Option<String>,
) -> Option<String> {
    // The parenthesized form first: `at fn (loc)`. The tail inside the
    // last parens is the only candidate; anything unparseable stays raw.
    if let Some(open) = line.rfind('(') {
        if let Some(close) = line[open..].rfind(')') {
            let inner = &line[open + 1..open + close];
            if let Some(mapped) = map_location(inner.trim()) {
                return Some(format!(
                    "{}{}{}",
                    &line[..open + 1],
                    mapped,
                    &line[open + close..]
                ));
            }
        }
    }
    // The bare form: `at loc` at the line end. Trim first: the candidate
    // is a whitespace-delimited token, so without the trim a trailing
    // space would fold the whole line into the prefix and append the
    // mapping after it (duplicating the frame).
    let end = line.trim_end().len();
    let candidate = line[..end].split_whitespace().next_back()?;
    let mapped = map_location(candidate)?;
    Some(format!(
        "{}{}{}",
        &line[..end - candidate.len()],
        mapped,
        &line[end..]
    ))
}

/// A V8 stack line with its bundle tail mapped in place:
/// `    at handler (index.js:21:27)` → `    at handler (src/app.ts:5:10)`.
/// `None` when the line carries no mappable bundle frame (plain log text,
/// Python frames, internals), so callers keep the raw line untouched.
pub fn mapped_frame_line(map: &sourcemap::SourceMap, line: &str) -> Option<String> {
    map_frame_line(line, |location| mapped_location(map, location))
}

/// One browser frame location split into file path + 0-based line/col.
/// Full URLs (`https://host[:port]/path/file.js:line:col`, with an
/// optional trailing `)` from a sliced `at fn (url:line:col)` form) strip
/// to their path (`/path/file.js`); bare locations (`file.js:line:col`)
/// are kept as-is. Columns and lines are 1-based, converted like
/// [`split_worker_location`]. `None` for anything else: other schemes
/// (`chrome-extension://`, `webpack://`, `data:`, `blob:`, `file://`),
/// `node:` internals, `<anonymous>` and other bracketed names, and frames
/// without a `:line:col` tail. The strictness is load-bearing like the
/// Worker allowlist: the token lookup is purely positional, so anything
/// else would map to a wrong app position instead of missing.
pub fn split_browser_location(frame: &str) -> Option<(String, u32, u32)> {
    let mut frame = frame.trim();
    // A sliced parenthesized form may carry its closing paren.
    if let Some(stripped) = frame.strip_suffix(')') {
        frame = stripped;
    }
    let (head, col) = frame.rsplit_once(':')?;
    let col: u32 = col.parse().ok()?;
    let (file, line) = head.rsplit_once(':')?;
    let line: u32 = line.parse().ok()?;
    if line == 0 {
        return None;
    }
    if let Some(scheme_end) = file.find("://") {
        let scheme = &file[..scheme_end];
        if scheme != "http" && scheme != "https" {
            return None;
        }
        let after_scheme = &file[scheme_end + 3..];
        let path = &after_scheme[after_scheme.find('/')?..];
        // Query strings and fragments are not part of the served path.
        let path = path.split(&['?', '#'][..]).next()?;
        if path.split('/').next_back().is_none_or(str::is_empty) {
            return None;
        }
        Some((path.to_string(), line - 1, col.saturating_sub(1)))
    } else {
        // Bare form: no scheme left, so any colon is a `node:`-style
        // internal or some other unmappable name.
        if file.contains(':') {
            return None;
        }
        let file = file.trim();
        if file.is_empty() || file.starts_with('<') || file.starts_with('(') {
            return None;
        }
        Some((file.to_string(), line - 1, col.saturating_sub(1)))
    }
}

/// The manifest's served-JS key for one browser frame location: the URL
/// path minus its leading `/` (e.g. `assets/index-abc.js`), or the bare
/// location as-is.
fn browser_js_key(location: &str) -> Option<String> {
    let (path, _, _) = split_browser_location(location)?;
    Some(path.strip_prefix('/').unwrap_or(&path).to_string())
}

/// The original position for one browser frame location against one parsed
/// client map, or `None` when the map has no token for it. Greatest-lower-
/// bound, like [`mapped_location`]: a minified column still lands on its
/// token.
pub fn mapped_browser_location(map: &sourcemap::SourceMap, location: &str) -> Option<String> {
    let (_, line, col) = split_browser_location(location)?;
    let token = map.lookup_token(line, col)?;
    let source = token.get_source()?;
    Some(format!(
        "{}:{}:{}",
        source,
        token.get_src_line() + 1,
        token.get_src_col() + 1
    ))
}

/// One parsed map per sha, loaded on first use for that sha. The cache
/// borrow (`'c`) and the key lifetime (`'s`) stay separate: unifying them
/// would hold the mutable borrow for the whole caller.
fn cached_map<'c, 's>(
    cache: &'c mut HashMap<&'s str, Option<sourcemap::SourceMap>>,
    data_dir: &Path,
    slug: &str,
    sha: &'s str,
) -> Option<&'c sourcemap::SourceMap> {
    cache
        .entry(sha)
        .or_insert_with(|| load_worker_map(data_dir, slug, sha))
        .as_ref()
}

/// One parsed client map per (sha, served JS path), loaded on first use.
/// Same split-borrow shape as `cached_map`: the map cache and the borrow
/// stay separate so one call parses each combination once.
fn cached_client_map<'c, 's>(
    maps: &'c mut HashMap<(&'s str, String), Option<sourcemap::SourceMap>>,
    data_dir: &Path,
    slug: &str,
    sha: &'s str,
    js_key: &str,
) -> Option<&'c sourcemap::SourceMap> {
    maps.entry((sha, js_key.to_string()))
        .or_insert_with(|| load_client_map(data_dir, slug, sha, js_key))
        .as_ref()
}

/// A read's symbolication state: the deploy shas plus one parsed Worker map
/// per sha and one parsed client map per (sha, served JS path) actually
/// referenced, so a page of fifty frames parses each map once. Frames
/// without a deploy or a token map to `None` (the caller keeps raw).
pub struct Symbolicator<'a> {
    data_dir: &'a Path,
    slug: &'a str,
    shas: &'a [(String, i64)],
    cache: HashMap<&'a str, Option<sourcemap::SourceMap>>,
    client_maps: HashMap<(&'a str, String), Option<sourcemap::SourceMap>>,
}

impl<'a> Symbolicator<'a> {
    /// Symbolicate against `shas` (newest-first successful deploys, see
    /// [`deploy_shas`]) with maps under `data_dir`. A `None` data dir (the
    /// test fake has no pipeline) maps nothing: every frame stays raw.
    pub fn new(
        data_dir: Option<&'a Path>,
        slug: &'a str,
        shas: &'a [(String, i64)],
    ) -> Option<Self> {
        Some(Self {
            data_dir: data_dir?,
            slug,
            shas,
            cache: HashMap::new(),
            client_maps: HashMap::new(),
        })
    }

    /// The original position for one browser location against the client
    /// maps of one deploy sha, or `None` to keep the raw location. Each
    /// line may name a different served file, so the map is resolved per
    /// location (and cached per sha plus served path).
    fn mapped_browser_location(&mut self, sha: &'a str, location: &str) -> Option<String> {
        let key = browser_js_key(location)?;
        let map = cached_client_map(&mut self.client_maps, self.data_dir, self.slug, sha, &key)?;
        let (_, line, col) = split_browser_location(location)?;
        let token = map.lookup_token(line, col)?;
        let source = token.get_source()?;
        Some(format!(
            "{}:{}:{}",
            source,
            token.get_src_line() + 1,
            token.get_src_col() + 1
        ))
    }

    /// A V8 stack line with its browser tail mapped in place, or `None` to
    /// keep the raw line. Browser-only (no Worker attempt): the per-line
    /// fallback behind [`Symbolicator::mapped_line`].
    fn mapped_browser_line(&mut self, sha: &'a str, line: &str) -> Option<String> {
        map_frame_line(line, |location| self.mapped_browser_location(sha, location))
    }

    /// The original position for one stored browser frame, or `None` to
    /// keep the raw frame. Browser-only (no Worker attempt): one
    /// [`symbolicate_browser_frame`] call's worth, for callers that
    /// already know the frame is a browser frame.
    pub fn mapped_browser_frame(&mut self, ts_secs: i64, frame: Option<&str>) -> Option<String> {
        let f = frame?;
        let sha = sha_for_ts(self.shas, ts_secs)?;
        self.mapped_browser_line(sha, f)
    }

    /// The original position for one stored issue frame, or `None` to keep
    /// the raw frame. `ts_secs` is the frame's unix timestamp (the issue's
    /// `last_seen` in seconds). Worker frames map first (unchanged
    /// behavior); browser frames fall through to the deploy's client maps.
    pub fn mapped_frame(&mut self, ts_secs: i64, frame: Option<&str>) -> Option<String> {
        // The stored frame is one location (`at ... (index.js:L:C)` or a
        // bare tail); map the location and keep the surrounding frame text.
        let f = frame?;
        let sha = sha_for_ts(self.shas, ts_secs)?;
        if let Some(map) = cached_map(&mut self.cache, self.data_dir, self.slug, sha) {
            let worker = mapped_frame_line(map, f)
                .or_else(|| mapped_location(map, f.trim()).map(|m| m.to_string()));
            if worker.is_some() {
                return worker;
            }
        }
        self.mapped_browser_line(sha, f)
    }

    /// The line with its bundle or browser tail mapped in place, or `None`
    /// to keep the raw line. `ts_secs` is the line's unix timestamp
    /// (`app_log` seconds). Worker frames map first (unchanged behavior);
    /// anything the Worker map refuses falls through to the client maps.
    pub fn mapped_line(&mut self, ts_secs: i64, line: &str) -> Option<String> {
        let sha = sha_for_ts(self.shas, ts_secs)?;
        if let Some(map) = cached_map(&mut self.cache, self.data_dir, self.slug, sha) {
            if let Some(worker) = mapped_frame_line(map, line) {
                return Some(worker);
            }
        }
        self.mapped_browser_line(sha, line)
    }
}

/// Symbolicate one browser frame against the newest successful deploy at
/// or before the frame's timestamp. The client maps parse once per (sha,
/// served path) per call. `None` keeps the raw frame: no deploy predates
/// it, no manifest, an unknown file, or a bad map.
pub fn symbolicate_browser_frame(
    data_dir: &Path,
    slug: &str,
    shas: &[(String, i64)],
    frame_ts_secs: i64,
    frame: &str,
) -> Option<String> {
    let mut sym =
        Symbolicator::new(Some(data_dir), slug, shas).expect("a data dir always symbolicates");
    sym.mapped_browser_frame(frame_ts_secs, Some(frame))
}

/// Symbolicate one issue frame plus a set of log lines against the newest
/// successful deploy at or before each timestamp. Worker frames map first
/// (unchanged behavior); anything the Worker map refuses falls through to
/// the deploy's client maps, so browser frames map with no caller change.
/// Maps parse once per sha (plus once per served client path) per call.
/// Frames without a deploy or a token keep their raw text: the
/// return carries the mapped frame (or the raw one) and, per line, the
/// mapped line (or `None` to keep the raw line).
pub fn symbolicate_issue(
    data_dir: &Path,
    slug: &str,
    shas: &[(String, i64)],
    frame_ts_secs: i64,
    frame: Option<&str>,
    lines: &[(i64, String)],
) -> (Option<String>, Vec<Option<String>>) {
    let mut sym =
        Symbolicator::new(Some(data_dir), slug, shas).expect("a data dir always symbolicates");
    let mapped_frame = sym.mapped_frame(frame_ts_secs, frame);
    let mapped_lines = lines
        .iter()
        .map(|(ts, line)| sym.mapped_line(*ts, line))
        .collect();
    (mapped_frame, mapped_lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal v3 map: `index.js` line 1 col 1 maps to `src/app.ts` 1:1.
    /// `mappings: "AAAA"` is one segment (gen col 0, source 0, src line 0,
    /// src col 0, no name).
    fn test_map_bytes() -> Vec<u8> {
        br#"{"version":3,"sources":["src/app.ts"],"names":[],"mappings":"AAAA"}"#.to_vec()
    }

    fn test_map() -> sourcemap::SourceMap {
        sourcemap::SourceMap::from_slice(&test_map_bytes()).unwrap()
    }

    #[test]
    fn worker_location_parses_one_based_positions() {
        assert_eq!(
            split_worker_location("index.js:21:27"),
            Some(("index.js", 20, 26))
        );
        // Zero lines and columns saturate instead of underflowing.
        assert_eq!(
            split_worker_location("index.js:1:0"),
            Some(("index.js", 0, 0))
        );
    }

    #[test]
    fn worker_location_accepts_bare_bundle_names() {
        // Real fleets report the entry bare: upstream's `worker.js` and the
        // fork's `index.js` module name alike.
        assert_eq!(
            split_worker_location("worker.js:21:27"),
            Some(("worker.js", 20, 26))
        );
        assert_eq!(
            split_worker_location("index.js:21:27"),
            Some(("index.js", 20, 26))
        );
    }

    #[test]
    fn worker_location_rejects_non_bundle_frames() {
        // `node:` internals, paths, unknown bare names, and Python frames
        // never reach a map lookup: the positional lookup would map them to
        // a wrong app position instead of missing.
        for location in [
            "node:internal/modules:5:10",
            "node:events:1:1",
            "events:1:1",
            "server.ts:1:1",
            "file:///app/index.js:1:2",
            "src/index.js:1:2",
            "index.js:0:1",
            "not-a-location",
            "index.js:1",
        ] {
            assert_eq!(split_worker_location(location), None, "{location}");
        }
    }

    #[test]
    fn mapped_frame_line_preserves_trailing_whitespace() {
        let map = test_map();
        assert_eq!(
            mapped_frame_line(&map, "    at handler (index.js:1:1)  "),
            Some("    at handler (src/app.ts:1:1)  ".to_string())
        );
        assert_eq!(
            mapped_frame_line(&map, "    at index.js:1:1\t"),
            Some("    at src/app.ts:1:1\t".to_string())
        );
    }

    #[test]
    fn mapped_location_resolves_through_the_map() {
        assert_eq!(
            mapped_location(&test_map(), "index.js:1:1"),
            Some("src/app.ts:1:1".to_string())
        );
        // Past the only mapping the greatest-lower-bound token still wins.
        assert_eq!(
            mapped_location(&test_map(), "index.js:9:99"),
            Some("src/app.ts:1:1".to_string())
        );
    }

    #[test]
    fn mapped_frame_line_substitutes_the_bundle_tail() {
        let map = test_map();
        assert_eq!(
            mapped_frame_line(&map, "    at handler (index.js:1:1)"),
            Some("    at handler (src/app.ts:1:1)".to_string())
        );
        assert_eq!(
            mapped_frame_line(&map, "    at index.js:1:1"),
            Some("    at src/app.ts:1:1".to_string())
        );
        // Plain text and foreign frames pass through as `None`.
        assert_eq!(mapped_frame_line(&map, "GET / 200"), None);
        assert_eq!(
            mapped_frame_line(&map, "    at foo (node:internal/x:1:1)"),
            None
        );
    }

    #[tokio::test]
    async fn store_round_trips_and_prunes_old_shas() {
        let data = tempfile::tempdir().unwrap();
        let slug = "shop";
        let sha_new = "aa".repeat(32);
        let sha_old = "bb".repeat(32);
        // A stale dir from a crashed deploy (no manifest) prunes away, and
        // only the kept sha survives.
        let stale = app_maps_dir(data.path(), slug).join("cc".repeat(32));
        tokio::fs::create_dir_all(&stale).await.unwrap();
        let keep = vec![(sha_new.clone(), 2), (sha_old.clone(), 1)];
        let note = store_worker_map(
            data.path(),
            slug,
            &sha_new,
            MapRead::Found(test_map_bytes()),
            &keep,
        )
        .await;
        assert_eq!(note, "sourcemaps: stored the worker map");
        assert!(load_worker_map(data.path(), slug, &sha_new).is_some());
        assert!(!stale.exists());
        // Pruning to the newest sha drops the older dir.
        let keep = vec![(sha_new.clone(), 2)];
        prune_maps(&app_maps_dir(data.path(), slug), &keep).await;
        assert!(!app_maps_dir(data.path(), slug).join(&sha_old).exists());
        assert!(app_maps_dir(data.path(), slug)
            .join(&sha_new)
            .join(WORKER_MAP_FILE)
            .exists());
    }

    #[tokio::test]
    async fn store_refuses_bad_inputs_without_failing() {
        let data = tempfile::tempdir().unwrap();
        let keep: Vec<(String, i64)> = vec![];
        // No bytes: cello had nothing to map (asset-only, Python, missing
        // sibling) — storing nothing is the answer, not an error.
        let note =
            store_worker_map(data.path(), "s", &"aa".repeat(32), MapRead::Absent, &keep).await;
        assert!(note.contains("nothing to map"), "{note}");
        // Over-cap surfaces as its own refusal, not a truncated map.
        let note =
            store_worker_map(data.path(), "s", &"aa".repeat(32), MapRead::OverCap, &keep).await;
        assert!(note.contains("size cap"), "{note}");
        // A hostile sha never becomes a path.
        let note = store_worker_map(
            data.path(),
            "s",
            "../../etc",
            MapRead::Found(test_map_bytes()),
            &keep,
        )
        .await;
        assert!(note.contains("bad deploy sha"), "{note}");
        assert!(!data.path().join(MAPS_DIR).join("etc").exists());
        // Oversize and broken maps refuse before touching disk.
        let note = store_worker_map(
            data.path(),
            "s",
            &"aa".repeat(32),
            MapRead::Found(vec![0u8; MAX_MAP_BYTES as usize + 1]),
            &keep,
        )
        .await;
        assert!(note.contains("size cap"), "{note}");
        let note = store_worker_map(
            data.path(),
            "s",
            &"aa".repeat(32),
            MapRead::Found(b"not a map".to_vec()),
            &keep,
        )
        .await;
        assert!(note.contains("not a v3"), "{note}");
        assert!(!data.path().join(MAPS_DIR).join("s").exists());
    }

    #[tokio::test]
    async fn read_map_file_rejects_the_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        // Missing is absent, not an error.
        assert_eq!(
            read_map_file(&dir.path().join("nope.map")).await,
            MapRead::Absent
        );
        // A symlink to a good map is still refused: the app uid must not
        // redirect the read.
        let target = dir.path().join("real.map");
        std::fs::write(&target, test_map_bytes()).unwrap();
        #[cfg(unix)]
        {
            let link = dir.path().join("link.map");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert_eq!(read_map_file(&link).await, MapRead::Absent);
        }
        // Directories are not maps.
        assert_eq!(read_map_file(dir.path()).await, MapRead::Absent);
        // Empty files are absent, not corrupt.
        let empty = dir.path().join("empty.map");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(read_map_file(&empty).await, MapRead::Absent);
        // Over the cap reads as over-cap, never truncated.
        let big = dir.path().join("big.map");
        std::fs::write(&big, vec![0u8; MAX_MAP_BYTES as usize + 1]).unwrap();
        assert_eq!(read_map_file(&big).await, MapRead::OverCap);
        // Exactly at the cap still reads whole: the cap bounds the read,
        // and the store's own size check decides what to keep.
        let edge = dir.path().join("edge.map");
        std::fs::write(&edge, vec![0u8; MAX_MAP_BYTES as usize]).unwrap();
        assert!(matches!(read_map_file(&edge).await, MapRead::Found(_)));
        // And the plain case round-trips.
        assert_eq!(
            read_map_file(&target).await,
            MapRead::Found(test_map_bytes())
        );
    }

    #[test]
    fn sha_joins_frames_to_their_deploy() {
        let shas = vec![
            ("new".to_string(), 2_000_000),
            ("old".to_string(), 1_000_000),
        ];
        assert_eq!(sha_for_ts(&shas, 1_500), Some("old"));
        assert_eq!(sha_for_ts(&shas, 2_500), Some("new"));
        assert_eq!(sha_for_ts(&shas, 500), None);
    }

    /// The read-time join: only successful deploys, newest first — a failed
    /// or queued row never maps a frame.
    #[tokio::test]
    async fn deploy_shas_lists_success_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        sqlx::query("INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) VALUES ('owner1', 'o@example.com', 0, 0, 0)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, last_activity_at, created_at) \
             VALUES ('app1', 'shop', 'owner1', 10125, 21001, 22001, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        for (id, sha, status, created_at) in [
            ("d-old", "aa".repeat(32), "success", 1_000_000),
            ("d-failed", "bb".repeat(32), "failed", 2_000_000),
            ("d-new", "cc".repeat(32), "success", 3_000_000),
            ("d-queued", "dd".repeat(32), "building", 4_000_000),
        ] {
            sqlx::query(
                "INSERT INTO deploy (id, app_id, sha, kind, status, created_at) \
                 VALUES (?1, 'app1', ?2, 'main', ?3, ?4)",
            )
            .bind(id)
            .bind(&sha)
            .bind(status)
            .bind(created_at)
            .execute(&pool)
            .await
            .unwrap();
        }
        let shas = deploy_shas(&pool, "app1").await;
        assert_eq!(
            shas,
            vec![("cc".repeat(32), 3_000_000), ("aa".repeat(32), 1_000_000),]
        );
        assert!(deploy_shas(&pool, "no-such-app").await.is_empty());
        // A failed deploy still serves its version when the migrate step ran
        // after the upload: with `last_deploy_sha` on it, its map joins, or
        // the live version's frames would map against the previous deploy.
        sqlx::query(
            "INSERT INTO deploy (id, app_id, sha, kind, status, created_at) \
             VALUES ('d-live-failed', 'app1', 'ee', 'main', 'failed', 4000000)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE app SET last_deploy_sha = 'ee' WHERE id = 'app1'")
            .execute(&pool)
            .await
            .unwrap();
        let shas = deploy_shas(&pool, "app1").await;
        assert_eq!(
            shas.into_iter().map(|(s, _)| s).collect::<Vec<_>>(),
            vec!["ee".to_string(), "cc".repeat(32), "aa".repeat(32)]
        );
    }

    #[test]
    fn symbolicate_issue_maps_frame_and_lines_per_timestamp() {
        let data = tempfile::tempdir().unwrap();
        let dir = app_maps_dir(data.path(), "shop").join("aa".repeat(32));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(WORKER_MAP_FILE), test_map_bytes()).unwrap();
        std::fs::write(
            dir.join(MANIFEST_FILE),
            serde_json::to_vec(&MapManifest {
                worker: Some(WORKER_MAP_FILE.to_string()),
            })
            .unwrap(),
        )
        .unwrap();
        let shas = vec![("aa".repeat(32), 1_000_000)];
        let (frame, lines) = symbolicate_issue(
            data.path(),
            "shop",
            &shas,
            1_500,
            Some("at handler (index.js:1:1)"),
            &[
                (1_500, "    at handler (index.js:1:1)".to_string()),
                (500, "    at handler (index.js:1:1)".to_string()),
                (1_500, "GET / 200".to_string()),
            ],
        );
        // The frame and the in-range line map; the pre-deploy line and the
        // plain line keep their raw text (`None`).
        assert_eq!(frame.as_deref(), Some("at handler (src/app.ts:1:1)"));
        assert_eq!(
            lines,
            vec![
                Some("    at handler (src/app.ts:1:1)".to_string()),
                None,
                None,
            ]
        );
    }

    /// A minimal v3 client map: the served `assets/app-abc.js` line 1 col
    /// 1 maps to `../src/app.tsx` 1:1.
    fn client_test_map_bytes() -> Vec<u8> {
        br#"{"version":3,"sources":["../src/app.tsx"],"names":[],"mappings":"AAAA"}"#.to_vec()
    }

    /// One sha dir carrying a client manifest for `assets/app-abc.js`.
    fn seed_client_maps(data: &Path, slug: &str, sha: &str) {
        let dir = app_maps_dir(data, slug).join(sha).join(CLIENT_MAPS_DIR);
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("assets/app-abc.js.map"), client_test_map_bytes()).unwrap();
        let mut maps = HashMap::new();
        maps.insert(
            "assets/app-abc.js".to_string(),
            "client/assets/app-abc.js.map".to_string(),
        );
        std::fs::write(
            app_maps_dir(data, slug)
                .join(sha)
                .join(CLIENT_MANIFEST_FILE),
            serde_json::to_vec(&ClientManifest { maps }).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn browser_location_parses_urls_and_bare_names() {
        assert_eq!(
            split_browser_location("https://example.com/assets/app-abc.js:10:20"),
            Some(("/assets/app-abc.js".to_string(), 9, 19))
        );
        // Ports, bare names, and a sliced closing paren.
        assert_eq!(
            split_browser_location("https://example.com:8443/a/b.js:1:2)"),
            Some(("/a/b.js".to_string(), 0, 1))
        );
        assert_eq!(
            split_browser_location("http://localhost:3000/app.js:3:4"),
            Some(("/app.js".to_string(), 2, 3))
        );
        assert_eq!(
            split_browser_location("assets/app-abc.js:3:4"),
            Some(("assets/app-abc.js".to_string(), 2, 3))
        );
        assert_eq!(
            split_browser_location("app.js:1:1"),
            Some(("app.js".to_string(), 0, 0))
        );
        // Query strings and fragments are not part of the served path.
        assert_eq!(
            split_browser_location("https://example.com/a.js?x=1:2:3"),
            Some(("/a.js".to_string(), 1, 2))
        );
    }

    #[test]
    fn browser_location_rejects_foreign_frames() {
        for location in [
            "chrome-extension://abc/app.js:1:1",
            "webpack:///src/app.ts:1:1",
            "data:text/javascript,foo:1:1",
            "blob:https://example.com/uuid:1:1",
            "file:///app/index.js:1:2",
            "node:events:1:1",
            "node:internal/modules:5:10",
            "<anonymous>:1:1",
            "https://example.com:1:2",
            "https://example.com/",
            "index.js:1",
            "index.js:0:1",
            "not-a-location",
        ] {
            assert_eq!(split_browser_location(location), None, "{location}");
        }
    }

    #[test]
    fn browser_location_maps_through_the_client_manifest() {
        let data = tempfile::tempdir().unwrap();
        let sha = "aa".repeat(32);
        seed_client_maps(data.path(), "shop", &sha);
        let map = load_client_map(data.path(), "shop", &sha, "assets/app-abc.js").unwrap();
        assert_eq!(
            mapped_browser_location(&map, "https://example.com/assets/app-abc.js:1:1"),
            Some("../src/app.tsx:1:1".to_string())
        );
        // Manifest misses and bad shas render raw (`None`).
        assert!(load_client_map(data.path(), "shop", &sha, "assets/other.js").is_none());
        assert!(load_client_map(data.path(), "shop", "../../etc", "assets/app-abc.js").is_none());
        assert!(
            load_client_map(data.path(), "shop", &"bb".repeat(32), "assets/app-abc.js").is_none()
        );
    }

    #[test]
    fn browser_location_rejects_crafted_manifest_paths() {
        let data = tempfile::tempdir().unwrap();
        let sha = "aa".repeat(32);
        let dir = app_maps_dir(data.path(), "shop").join(&sha);
        std::fs::create_dir_all(dir.join(CLIENT_MAPS_DIR)).unwrap();
        let mut maps = HashMap::new();
        maps.insert("assets/evil.js".to_string(), "../worker.js.map".to_string());
        maps.insert("assets/abs.js".to_string(), "/etc/passwd".to_string());
        std::fs::write(
            dir.join(CLIENT_MANIFEST_FILE),
            serde_json::to_vec(&ClientManifest { maps }).unwrap(),
        )
        .unwrap();
        assert!(load_client_map(data.path(), "shop", &sha, "assets/evil.js").is_none());
        assert!(load_client_map(data.path(), "shop", &sha, "assets/abs.js").is_none());
    }

    #[tokio::test]
    async fn collect_stages_client_maps_and_deletes_them_from_the_deploy_root() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("assets")).unwrap();
        std::fs::write(
            root.path().join("assets/app-abc.js.map"),
            client_test_map_bytes(),
        )
        .unwrap();
        std::fs::create_dir_all(root.path().join("nested/deep")).unwrap();
        std::fs::write(
            root.path().join("nested/deep/other.js.map"),
            client_test_map_bytes(),
        )
        .unwrap();
        // Served bytes stay: only the maps leave the deploy root.
        std::fs::write(root.path().join("assets/app-abc.js"), "minified").unwrap();
        // Dependency maps are skipped whole (never staged, never deleted).
        std::fs::create_dir_all(root.path().join("node_modules/dep")).unwrap();
        std::fs::write(
            root.path().join("node_modules/dep/dep.js.map"),
            client_test_map_bytes(),
        )
        .unwrap();
        // Over-cap and broken maps are deleted but never staged.
        std::fs::write(
            root.path().join("assets/big.js.map"),
            vec![0u8; MAX_MAP_BYTES as usize + 1],
        )
        .unwrap();
        std::fs::write(root.path().join("assets/broken.js.map"), b"not a map").unwrap();
        let collect = collect_client_maps(root.path()).await;
        assert!(
            collect.note.is_none(),
            "clean walk journals nothing: {:?}",
            collect.note
        );
        let mut staged: Vec<String> = collect.staged.iter().map(|(rel, _)| rel.clone()).collect();
        staged.sort();
        assert_eq!(
            staged,
            vec!["assets/app-abc.js.map", "nested/deep/other.js.map"]
        );
        // Serving exclusion is implied by deletion: cello walks the same
        // root, and the maps are gone from it.
        assert!(!root.path().join("assets/app-abc.js.map").exists());
        assert!(!root.path().join("nested/deep/other.js.map").exists());
        assert!(!root.path().join("assets/big.js.map").exists());
        assert!(!root.path().join("assets/broken.js.map").exists());
        assert!(root.path().join("assets/app-abc.js").is_file());
        assert!(root.path().join("node_modules/dep/dep.js.map").is_file());
        #[cfg(unix)]
        {
            // A symlinked map is never followed: the link is skipped whole
            // (never staged, left alone), while its target — a regular map
            // file — stages and deletes like any other map.
            let target = root.path().join("assets/real.js.map");
            std::fs::write(&target, client_test_map_bytes()).unwrap();
            std::os::unix::fs::symlink(&target, root.path().join("assets/link.js.map")).unwrap();
            let collect = collect_client_maps(root.path()).await;
            assert!(collect
                .staged
                .iter()
                .any(|(rel, _)| rel == "assets/real.js.map"));
            assert!(!collect.staged.iter().any(|(rel, _)| rel.contains("link")));
            assert!(root.path().join("assets/link.js.map").is_symlink());
            assert!(!target.exists());
        }
    }

    #[tokio::test]
    async fn collect_caps_staged_maps_but_deletes_everything() {
        let root = tempfile::tempdir().unwrap();
        for i in 0..MAX_CLIENT_MAPS + 1 {
            std::fs::write(
                root.path().join(format!("chunk-{i}.js.map")),
                client_test_map_bytes(),
            )
            .unwrap();
        }
        let collect = collect_client_maps(root.path()).await;
        assert_eq!(collect.staged.len(), MAX_CLIENT_MAPS);
        let note = collect.note.expect("truncation journals one line");
        assert!(note.contains("over the file cap"), "{note}");
        let remaining: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "map"))
            .collect();
        assert!(remaining.is_empty(), "extras still leave the deploy root");
    }

    #[tokio::test]
    async fn store_client_maps_writes_manifest_and_prunes_old_shas() {
        let data = tempfile::tempdir().unwrap();
        let sha_new = "aa".repeat(32);
        let sha_old = "bb".repeat(32);
        // A stale sha dir with client assets drops with the prune.
        seed_client_maps(data.path(), "shop", &sha_old);
        let keep = vec![(sha_new.clone(), 2)];
        let note = store_client_maps(
            data.path(),
            "shop",
            &sha_new,
            vec![("assets/app-abc.js.map".to_string(), client_test_map_bytes())],
            &keep,
        )
        .await;
        assert_eq!(note, "sourcemaps: stored 1 client maps");
        let dir = app_maps_dir(data.path(), "shop").join(&sha_new);
        assert!(dir.join("client/assets/app-abc.js.map").is_file());
        let manifest: ClientManifest =
            serde_json::from_slice(&std::fs::read(dir.join(CLIENT_MANIFEST_FILE)).unwrap())
                .unwrap();
        assert_eq!(
            manifest.maps.get("assets/app-abc.js").map(String::as_str),
            Some("client/assets/app-abc.js.map")
        );
        assert!(!app_maps_dir(data.path(), "shop").join(&sha_old).exists());
        // Empty staging stores nothing and refuses nothing.
        let note = store_client_maps(data.path(), "shop", &sha_new, vec![], &keep).await;
        assert!(note.contains("no client maps"), "{note}");
        // A hostile sha never becomes a path.
        let note = store_client_maps(
            data.path(),
            "shop",
            "../../etc",
            vec![("assets/app-abc.js.map".to_string(), client_test_map_bytes())],
            &keep,
        )
        .await;
        assert!(note.contains("bad deploy sha"), "{note}");
        assert!(!data.path().join("etc").exists());
    }

    #[test]
    fn symbolicate_browser_frame_maps_and_misses() {
        let data = tempfile::tempdir().unwrap();
        let sha = "aa".repeat(32);
        seed_client_maps(data.path(), "shop", &sha);
        let shas = vec![(sha.clone(), 1_000_000)];
        assert_eq!(
            symbolicate_browser_frame(
                data.path(),
                "shop",
                &shas,
                1_500,
                "    at onClick (https://example.com/assets/app-abc.js:1:1)",
            )
            .as_deref(),
            Some("    at onClick (../src/app.tsx:1:1)")
        );
        // Bare locations map too; unknown files, pre-deploy timestamps,
        // and unknown apps keep their raw text (`None`).
        assert_eq!(
            symbolicate_browser_frame(data.path(), "shop", &shas, 1_500, "assets/app-abc.js:1:1")
                .as_deref(),
            Some("../src/app.tsx:1:1")
        );
        assert!(symbolicate_browser_frame(
            data.path(),
            "shop",
            &shas,
            1_500,
            "    at onClick (https://example.com/assets/other.js:1:1)",
        )
        .is_none());
        assert!(symbolicate_browser_frame(
            data.path(),
            "shop",
            &shas,
            500,
            "assets/app-abc.js:1:1"
        )
        .is_none());
        assert!(symbolicate_browser_frame(
            data.path(),
            "nope",
            &shas,
            1_500,
            "assets/app-abc.js:1:1"
        )
        .is_none());
    }

    #[test]
    fn symbolicate_issue_falls_back_to_client_maps() {
        let data = tempfile::tempdir().unwrap();
        let sha = "aa".repeat(32);
        // No Worker manifest at all: the browser frame still maps against
        // the client manifest, and Worker behavior is unchanged elsewhere.
        seed_client_maps(data.path(), "shop", &sha);
        let shas = vec![(sha, 1_000_000)];
        let (frame, lines) = symbolicate_issue(
            data.path(),
            "shop",
            &shas,
            1_500,
            Some("at onClick (https://example.com/assets/app-abc.js:1:1)"),
            &[
                (
                    1_500,
                    "    at onClick (https://example.com/assets/app-abc.js:1:1)".to_string(),
                ),
                (1_500, "    at handler (index.js:1:1)".to_string()),
            ],
        );
        assert_eq!(frame.as_deref(), Some("at onClick (../src/app.tsx:1:1)"));
        assert_eq!(
            lines,
            vec![
                Some("    at onClick (../src/app.tsx:1:1)".to_string()),
                None,
            ]
        );
    }
}
