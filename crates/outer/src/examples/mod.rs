//! Copy-paste patterns served over the public `examples` MCP tool, and
//! applied by `add_example` / `create_app {examples}`.
//!
//! The patterns live in `examples/` in the `vice` repo, vendored
//! into the store as a git bundle at the pinned sha (see [`crate::templates`]).
//! [`list`] and [`get`] extract only `examples/` into a cache dir under
//! Outer's data dir, once per sha, and serve from there. A pinned sha with no
//! `examples/` yields an empty list. A bad example is skipped with a warn and
//! never fails the whole list.
pub mod apply;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::store::Store;
use crate::templates::Template;

/// One file's listing entry: path plus its line count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileRef {
    pub path: String,
    pub lines: usize,
}

/// One row of the `examples` list: metadata plus the file listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Summary {
    pub name: String,
    pub title: String,
    pub summary: String,
    pub template: String,
    pub files: Vec<FileRef>,
}

/// One full example: the README plus every file's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExampleFile {
    pub path: String,
    pub text: String,
}

/// One full example: the README plus every file's text, plus the apply
/// metadata `add_example` plans from (`requires`, `nav`, `bindings`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavEntry {
    pub href: String,
    pub label: String,
    pub icon: String,
}

/// One full example: the README, every file's text, and the apply metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Example {
    pub name: String,
    pub title: String,
    pub summary: String,
    pub template: String,
    pub requires: Vec<String>,
    pub nav: Vec<NavEntry>,
    pub bindings: BTreeMap<String, Vec<BTreeMap<String, String>>>,
    pub packages: BTreeMap<String, String>,
    pub readme: String,
    pub files: Vec<ExampleFile>,
}

/// An example dir name: `^[a-z0-9][a-z0-9-]{0,38}[a-z0-9]$`.
pub fn is_valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.len() < 2 || bytes.len() > 40 {
        return false;
    }
    let edge = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if !edge(bytes[0]) || !edge(bytes[bytes.len() - 1]) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// An `example.json "packages"` key: an npm package name, optionally scoped.
pub fn is_valid_package(name: &str) -> bool {
    fn part(text: &str) -> bool {
        let bytes = text.as_bytes();
        !bytes.is_empty()
            && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit() || bytes[0] == b'~')
            && bytes
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"~-._".contains(b))
    }
    match name.strip_prefix('@') {
        Some(rest) => match rest.split_once('/') {
            Some((scope, name)) => part(scope) && part(name),
            None => false,
        },
        None => part(name),
    }
}

/// The `example.json` contract: title, summary, template, plus optional
/// `requires`, `nav`, `bindings` and `packages`. `dependencies` is not
/// supported and rejects the example; unknown fields are ignored.
#[derive(Debug, Deserialize)]
struct NavJson {
    href: String,
    label: String,
    icon: String,
}

#[derive(Debug, Deserialize)]
struct ExampleJson {
    title: String,
    summary: String,
    template: String,
    #[serde(default)]
    requires: Vec<String>,
    #[serde(default)]
    nav: Vec<NavJson>,
    #[serde(default)]
    bindings: BTreeMap<String, Vec<BTreeMap<String, String>>>,
    #[serde(default)]
    packages: serde_json::Value,
    #[serde(default)]
    dependencies: Option<serde_json::Value>,
}

/// Largest single file an example may carry (contract: 64 KiB).
const MAX_EXAMPLE_FILE_BYTES: u64 = 64 * 1024;
/// Most files one example may carry (contract: 30).
const MAX_EXAMPLE_FILES: usize = 30;

/// Marker written after a sha's cache dir is fully extracted.
const READY: &str = "READY";
/// Marker written after a sha's cache dir gains its `reference/` copy.
/// Caches extracted before reference support have `READY` without this, so
/// the extractor rebuilds them once instead of serving a sha that hides
/// its reference docs.
const REFERENCE_READY: &str = "REFERENCE_READY";
/// The `reference/<scope>/` dirs the `docs` tool serves: component API docs
/// for the two stack libraries.
pub const REFERENCE_SCOPES: [&str; 2] = ["coatx", "ui-sdk"];
/// How long a racing caller waits for the winner's `READY`.
const EXTRACT_WAIT: Duration = Duration::from_secs(30);
/// A non-ready cache dir older than this is a crashed extraction: take over.
const STALE_AFTER: Duration = Duration::from_secs(600);

/// The cache root: one dir per vendored sha under Outer's data dir.
fn cache_root(data_dir: &Path) -> PathBuf {
    data_dir.join("examples")
}

/// List the valid examples at the current pin, optionally filtered to one
/// template. Sorted by name. No pin, or a pin with no `examples/`, is an
/// empty list.
pub async fn list(
    store: &Store,
    data_dir: &Path,
    template: Option<Template>,
) -> anyhow::Result<Vec<Summary>> {
    let dir = match ensure_extracted(store, data_dir).await? {
        None => return Ok(Vec::new()),
        Some(dir) => dir,
    };
    let id = template.map(|t| t.id());
    Ok(load_examples(&dir)
        .into_iter()
        .filter(|example| id.is_none_or(|id| example.template == id))
        .map(|example| example.summary())
        .collect())
}

/// The full example `name`, or `None` when it names no valid example.
/// An invalid name is the caller's bug: refused before touching the fs.
pub async fn get(store: &Store, data_dir: &Path, name: &str) -> anyhow::Result<Option<Example>> {
    anyhow::ensure!(is_valid_name(name), "bad example name {name:?}");
    let dir = match ensure_extracted(store, data_dir).await? {
        None => return Ok(None),
        Some(dir) => dir,
    };
    Ok(load_example(&dir.join(name), name))
}

impl Example {
    fn summary(&self) -> Summary {
        Summary {
            name: self.name.clone(),
            title: self.title.clone(),
            summary: self.summary.clone(),
            template: self.template.clone(),
            files: self
                .files
                .iter()
                .map(|file| FileRef {
                    path: file.path.clone(),
                    lines: file.text.lines().count(),
                })
                .collect(),
        }
    }

    /// The apply engine's view of this example.
    pub fn apply_input(&self) -> apply::ExampleInput {
        apply::ExampleInput {
            name: self.name.clone(),
            template: self.template.clone(),
            requires: self.requires.clone(),
            nav: self
                .nav
                .iter()
                .map(|item| apply::NavItem {
                    href: item.href.clone(),
                    label: item.label.clone(),
                    icon: item.icon.clone(),
                })
                .collect(),
            bindings: self.bindings.clone(),
            packages: self.packages.clone(),
            files: self
                .files
                .iter()
                .map(|file| (file.path.clone(), file.text.clone()))
                .collect(),
        }
    }
}

/// Extract `examples/` for the current [`crate::templates::TemplateRef`]
/// into the cache, once per sha. Concurrent first calls race on one atomic
/// `create_dir`: the winner extracts, the losers wait for its `READY`.
/// `Ok(None)` means no pin (or nothing vendored yet): serve an empty list.
async fn ensure_extracted(store: &Store, data_dir: &Path) -> anyhow::Result<Option<PathBuf>> {
    let Some(reference) = crate::templates::current_reference(store).await? else {
        return Ok(None);
    };
    // Same stale-bundle guard as `materialize`: a repin without a sync must
    // refuse here, before anything is extracted. (Unit tests vendor
    // synthetic repos, hence the gate.)
    #[cfg(not(test))]
    crate::templates::ensure_pinned(&reference)?;
    let root = cache_root(data_dir);
    std::fs::create_dir_all(&root)?;
    let target = root.join(&reference.sha);
    // Retire a finished pre-reference cache once: the rename is atomic,
    // so racing readers either see the complete old dir or wait for the
    // fresh extraction below — never a half-removed tree. The retired
    // dir is deleted once this call resolves a complete cache.
    let mut retired = None;
    if is_ready(&target) && !target.join(REFERENCE_READY).is_file() {
        retired = retire_old_format(&root, &reference.sha, &target).await?;
    }
    let out = extract_or_wait(store, &reference, &target).await;
    if let Some(old) = retired {
        let _ = std::fs::remove_dir_all(&old);
    }
    out
}

/// Move a finished pre-reference cache aside so a fresh extraction takes
/// its place. The `retire-lock` dir serializes the re-check+rename: a
/// caller descheduled across another caller's full upgrade re-checks
/// under the lock and sees the complete dir instead of moving a fresh
/// extraction aside. The fresh target's ownership still follows the same
/// `create_dir` rule the extraction uses.
async fn retire_old_format(
    root: &Path,
    sha: &str,
    target: &Path,
) -> anyhow::Result<Option<PathBuf>> {
    let lock = root.join(format!("{sha}.retire-lock"));
    while std::fs::create_dir(&lock).is_err() {
        if is_ready(target) && target.join(REFERENCE_READY).is_file() {
            return Ok(None);
        }
        if lock_is_stale(&lock) {
            let _ = std::fs::remove_dir(&lock);
            continue;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let out = if is_ready(target) && !target.join(REFERENCE_READY).is_file() {
        do_retire(root, sha, target)
    } else {
        Ok(None)
    };
    let _ = std::fs::remove_dir(&lock);
    out
}

/// A lock dir older than this is a crashed upgrade: take over. The lock
/// only spans a re-check plus one rename, so any older lock is abandoned.
fn lock_is_stale(lock: &Path) -> bool {
    match std::fs::metadata(lock).and_then(|meta| meta.modified()) {
        Ok(modified) => modified.elapsed().unwrap_or(Duration::ZERO) > Duration::from_secs(60),
        Err(_) => false,
    }
}

/// Move a finished cache dir aside under a unique sibling name. Returns
/// the retired path, or `None` when the target is already gone. Any
/// other failure is an error: the old-format dir must never be served
/// silently, and spinning on it would hang.
fn do_retire(root: &Path, sha: &str, target: &Path) -> anyhow::Result<Option<PathBuf>> {
    static RETIRED_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = RETIRED_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let retired = root.join(format!("{sha}.retired-{}-{id}", std::process::id()));
    match std::fs::rename(target, &retired) {
        Ok(()) => Ok(Some(retired)),
        Err(_) if !target.exists() => Ok(None),
        Err(err) => Err(anyhow::anyhow!(
            "retiring the examples cache at {}: {err:#}",
            target.display()
        )),
    }
}

/// Resolve the cache to a complete dir: the `create_dir` winner extracts,
/// the losers wait for its `READY`.
async fn extract_or_wait(
    store: &Store,
    reference: &crate::templates::TemplateRef,
    target: &Path,
) -> anyhow::Result<Option<PathBuf>> {
    loop {
        if is_ready(target) && target.join(REFERENCE_READY).is_file() {
            return Ok(Some(target.to_path_buf()));
        }
        if is_ready(target) {
            // The old-format dir came back after the retire (or the
            // retire was skipped): never serve it, never spin on it.
            anyhow::bail!(
                "examples cache at {} predates reference support",
                target.display()
            );
        }
        if std::fs::create_dir(target).is_ok() {
            return extract(store, reference, target)
                .await
                .map(|()| Some(target.to_path_buf()));
        }
        // Someone else is extracting (or crashed doing so).
        if wait_ready(target, EXTRACT_WAIT).await {
            continue;
        }
        // A crashed extraction leaves a stale dir with no `READY`: take over.
        if is_stale(target) {
            let _ = std::fs::remove_dir_all(target);
            if std::fs::create_dir(target).is_ok() {
                return extract(store, reference, target)
                    .await
                    .map(|()| Some(target.to_path_buf()));
            }
            if wait_ready(target, EXTRACT_WAIT).await {
                continue;
            }
        }
        anyhow::bail!(
            "timed out waiting for the examples cache at {}",
            target.display()
        )
    }
}

/// Clone the vendored bundle, check out the pin, and copy only `examples/`
/// into `target` (skipping symlinks: the contract forbids them). A pin with
/// no `examples/` leaves an empty `target`. A failure removes `target` so a
/// racing caller can take over.
async fn extract(
    store: &Store,
    reference: &crate::templates::TemplateRef,
    target: &Path,
) -> anyhow::Result<()> {
    let out = extract_inner(store, reference, target).await;
    if out.is_err() {
        let _ = std::fs::remove_dir_all(target);
    }
    out
}

async fn extract_inner(
    store: &Store,
    reference: &crate::templates::TemplateRef,
    target: &Path,
) -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let bundle_path = tmp.path().join("templates.bundle");
    if !store
        .get_to_file(&reference.bundle_key, &bundle_path)
        .await?
    {
        anyhow::bail!(
            "template bundle {} is missing from the store",
            reference.bundle_key
        );
    }
    let bundle_str = bundle_path.to_string_lossy().into_owned();
    let src = tmp.path().join("src");
    let src_str = src.to_string_lossy().into_owned();
    crate::templates::run_git(
        &[
            "clone",
            "--no-checkout",
            bundle_str.as_str(),
            src_str.as_str(),
        ],
        None,
        &[],
    )
    .await?;
    crate::templates::run_git(
        &["-C", src_str.as_str(), "checkout", reference.sha.as_str()],
        None,
        &[],
    )
    .await?;
    let head = crate::templates::run_git(&["-C", src_str.as_str(), "rev-parse", "HEAD"], None, &[])
        .await?;
    anyhow::ensure!(
        head.trim() == reference.sha,
        "vendored bundle checked out {}, want {}",
        head.trim(),
        reference.sha
    );
    let examples = src.join("examples");
    if examples.is_dir() {
        copy_examples(&examples, target)?;
    }
    let docs = src.join("reference");
    if docs.is_dir() {
        copy_examples(&docs, &target.join("reference"))?;
    }
    // The reference marker first: a dir with `READY` is always complete.
    std::fs::write(target.join(REFERENCE_READY), reference.sha.as_bytes())?;
    std::fs::write(target.join(READY), reference.sha.as_bytes())?;
    Ok(())
}

/// What a `reference/` lookup found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reference {
    /// The full Markdown of `reference/<scope>/index.md` (no name) or
    /// `reference/<scope>/<name>.md`.
    Found(String),
    /// The pin carries no `reference/` dir (or no pin is vendored): the
    /// caller reports a clear refusal, and everything else keeps working.
    NoReference,
    /// The scope has no entry `name`: the caller lists `valid`.
    UnknownName { scope: String, valid: Vec<String> },
}

/// Component API docs from the vendored bundle's `reference/`: `scope` is
/// `coatx` or `ui-sdk`, `name` is `None` for the scope index or `Some` for
/// one `reference/<scope>/<name>.md` file. Names pass [`is_valid_name`]
/// before touching the filesystem (no traversal); symlinks never resolve.
/// Every file caps at 64 KiB like example files.
pub async fn reference(
    store: &Store,
    data_dir: &Path,
    scope: &str,
    name: Option<&str>,
) -> anyhow::Result<Reference> {
    if !REFERENCE_SCOPES.contains(&scope) {
        return Ok(Reference::UnknownName {
            scope: scope.to_string(),
            valid: REFERENCE_SCOPES.iter().map(|s| s.to_string()).collect(),
        });
    }
    if let Some(name) = name {
        if !is_valid_name(name) {
            return Ok(Reference::UnknownName {
                scope: scope.to_string(),
                valid: valid_reference_names(store, data_dir, scope).await?,
            });
        }
    }
    let dir = match ensure_extracted(store, data_dir).await? {
        None => return Ok(Reference::NoReference),
        Some(dir) => dir,
    };
    let scope_dir = dir.join("reference").join(scope);
    let valid = list_reference_names(&scope_dir);
    let file = match name {
        None => scope_dir.join("index.md"),
        Some(name) => scope_dir.join(format!("{name}.md")),
    };
    // Symlinks never resolve: a linked entry reads as missing.
    if file
        .symlink_metadata()
        .is_ok_and(|kind| kind.file_type().is_symlink())
    {
        return Ok(Reference::UnknownName {
            scope: scope.to_string(),
            valid,
        });
    }
    let text = match std::fs::read(&file) {
        Ok(bytes) => bytes,
        Err(_) => {
            // No scope dir at all (or no index): the pin predates
            // `reference/`; a missing component lists what the scope has.
            if !scope_dir.is_dir() || name.is_none() {
                return Ok(Reference::NoReference);
            }
            return Ok(Reference::UnknownName {
                scope: scope.to_string(),
                valid,
            });
        }
    };
    if text.len() as u64 > MAX_EXAMPLE_FILE_BYTES {
        tracing::warn!(
            scope,
            name = name.unwrap_or("index"),
            "skipping oversized reference file"
        );
        return Ok(Reference::UnknownName {
            scope: scope.to_string(),
            valid,
        });
    }
    match String::from_utf8(text) {
        Ok(markdown) => Ok(Reference::Found(markdown)),
        Err(_) => {
            tracing::warn!(
                scope,
                name = name.unwrap_or("index"),
                "skipping non-UTF-8 reference file"
            );
            Ok(Reference::UnknownName {
                scope: scope.to_string(),
                valid,
            })
        }
    }
}

/// The sorted component names under `reference/<scope>/` in the vendored
/// bundle: every `<valid>.md` file minus the `index.md` overview.
pub async fn valid_reference_names(
    store: &Store,
    data_dir: &Path,
    scope: &str,
) -> anyhow::Result<Vec<String>> {
    let dir = match ensure_extracted(store, data_dir).await? {
        None => return Ok(Vec::new()),
        Some(dir) => dir,
    };
    Ok(list_reference_names(&dir.join("reference").join(scope)))
}

/// Every `<valid>.md` entry (minus `index.md`) in an extracted scope dir.
fn list_reference_names(scope_dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(scope_dir) {
        Ok(entries) => entries,
        Err(_) => return out,
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
            continue;
        }
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if path.extension().is_none_or(|ext| ext != "md") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if stem != "index" && is_valid_name(stem) {
            out.push(stem.to_string());
        }
    }
    out.sort();
    out
}

/// Copy the extracted `examples/` tree, skipping symlinks (forbidden by the
/// contract) rather than reproducing them.
fn copy_examples(src: &Path, dest: &Path) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            continue;
        }
        let to = dest.join(entry.file_name());
        if kind.is_dir() {
            copy_examples_dir(&entry.path(), &to)?;
        } else {
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

fn copy_examples_dir(src: &Path, dest: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dest)?;
    copy_examples(src, dest)
}

fn is_ready(dir: &Path) -> bool {
    dir.join(READY).is_file()
}

async fn wait_ready(dir: &Path, wait: Duration) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < wait {
        if is_ready(dir) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    is_ready(dir)
}

fn is_stale(dir: &Path) -> bool {
    if is_ready(dir) {
        return false;
    }
    match std::fs::metadata(dir).and_then(|meta| meta.modified()) {
        Ok(modified) => modified.elapsed().unwrap_or(Duration::ZERO) > STALE_AFTER,
        Err(_) => false,
    }
}

/// Every valid example in an extracted cache dir, sorted by name. A bad
/// example is skipped with a warn and never fails the whole list.
fn load_examples(dir: &Path) -> Vec<Example> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return out,
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
            continue;
        }
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == READY || !is_valid_name(&name) {
            continue;
        }
        if let Some(example) = load_example(&path, &name) {
            out.push(example);
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The validated `example.json "packages"` map: an object of package name
/// to minimum version, with the canonical engine's rejections word for
/// word. Absent (`null`) means no minimums.
fn check_packages_meta(
    name: &str,
    value: &serde_json::Value,
) -> Result<BTreeMap<String, String>, String> {
    let mut packages = BTreeMap::new();
    if value.is_null() {
        return Ok(packages);
    }
    let Some(entries) = value.as_object() else {
        return Err(format!(
            "example {name:?}: example.json \"packages\" must be an object of package name to minimum version"
        ));
    };
    for (pkg, req) in entries {
        if !is_valid_package(pkg) {
            return Err(format!(
                "example {name:?}: example.json \"packages\" has a bad package name {pkg:?}"
            ));
        }
        let rendered = serde_json::to_string(req).unwrap_or_else(|_| "\"?\"".to_string());
        let Some(req_text) = req.as_str() else {
            return Err(format!(
                "example {name:?}: example.json \"packages.{pkg}\" must be a \">=\" range or exact version, got {rendered}"
            ));
        };
        if apply::parse_requirement(req_text).is_none() {
            return Err(format!(
                "example {name:?}: example.json \"packages.{pkg}\" must be a \">=\" range or exact version, got {rendered}"
            ));
        }
        packages.insert(pkg.clone(), req_text.to_string());
    }
    Ok(packages)
}

/// One valid example, or `None` (with a warn) when it breaks the contract.
fn load_example(dir: &Path, name: &str) -> Option<Example> {
    let reject = |why: &str| {
        tracing::warn!(example = name, "skipping invalid example: {why}");
        None
    };
    let raw = std::fs::read(dir.join("example.json")).ok()?;
    let meta: ExampleJson = match serde_json::from_slice(&raw) {
        Ok(meta) => meta,
        Err(err) => return reject(&format!("bad example.json: {err:#}")),
    };
    if crate::templates::Template::from_id(&meta.template).is_none() {
        return reject(&format!("bad template {:?}", meta.template));
    }
    if meta.dependencies.is_some() {
        return reject("example.json \"dependencies\" is not supported (examples ship files only; add_example never touches package.json)");
    }
    for dep in &meta.requires {
        if !is_valid_name(dep) {
            return reject(&format!("bad requires entry {dep:?}"));
        }
    }
    let mut nav = Vec::with_capacity(meta.nav.len());
    for item in meta.nav {
        if item.href.is_empty() || !item.href.starts_with('/') {
            return reject(&format!("bad nav href {:?}", item.href));
        }
        if item.label.is_empty() {
            return reject(&format!("bad nav label for {:?}", item.href));
        }
        if !apply::is_valid_icon(&item.icon) {
            return reject(&format!("bad nav icon {:?}", item.icon));
        }
        nav.push(NavEntry {
            href: item.href,
            label: item.label,
            icon: item.icon,
        });
    }
    for key in meta.bindings.keys() {
        if key != "d1_databases" && key != "r2_buckets" {
            return reject(&format!(
                "bad bindings key {key:?}: want d1_databases or r2_buckets"
            ));
        }
    }
    let packages = match check_packages_meta(name, &meta.packages) {
        Ok(packages) => packages,
        Err(message) => return reject(&message),
    };
    let readme = match std::fs::read_to_string(dir.join("README.md")) {
        Ok(readme) => readme,
        Err(_) => return reject("missing README.md"),
    };
    let mut files = Vec::new();
    collect_files(dir, dir, &mut files)?;
    if files.len() > MAX_EXAMPLE_FILES {
        return reject(&format!(
            "{} files, at most {MAX_EXAMPLE_FILES}",
            files.len()
        ));
    }
    let mut out = Vec::with_capacity(files.len());
    for path in files {
        let full = dir.join(&path);
        let size = std::fs::metadata(&full).ok()?.len();
        if size > MAX_EXAMPLE_FILE_BYTES {
            return reject(&format!(
                "{path} is {size} bytes, at most {MAX_EXAMPLE_FILE_BYTES}"
            ));
        }
        match std::fs::read_to_string(&full) {
            Ok(text) => out.push(ExampleFile { path, text }),
            Err(_) => return reject(&format!("{path} is not UTF-8")),
        }
    }
    Some(Example {
        name: name.to_string(),
        title: meta.title,
        summary: meta.summary,
        template: meta.template,
        requires: meta.requires,
        nav,
        bindings: meta.bindings,
        packages,
        readme,
        files: out,
    })
}

/// Every regular file under an example dir as an app-relative path, sorted.
/// `example.json` and `README.md` are metadata, not app files. Symlinks are
/// skipped (forbidden by the contract).
fn collect_files(dir: &Path, base: &Path, out: &mut Vec<String>) -> Option<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir).ok()?.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
            tracing::warn!(
                file = %entry.path().display(),
                "skipping symlinked example file"
            );
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, base, out)?;
        } else if path.is_file() {
            let rel = path.strip_prefix(base).ok()?.to_string_lossy().into_owned();
            if rel != "example.json" && rel != "README.md" {
                out.push(rel);
            }
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::tools::examples::{examples as examples_tool, ExamplesInput};
    use crate::mcp::tools::Ctx;
    use crate::mcp::McpState;

    /// A live state for tool calls: memory store, temp dirs, no network.
    async fn tool_state(store: Store) -> McpState {
        let pool = crate::db::open_ephemeral().await.unwrap();
        let (auth_cfg, _) = crate::auth::test_support::test_config();
        let auth_state = crate::auth::AuthState {
            pool: pool.clone(),
            config: auth_cfg,
        };
        let mut state = McpState::for_tests(pool, auth_state);
        state.store = store;
        state
    }

    /// A templates repo with both starter folders plus `examples/`: each
    /// entry is `(example name, [(app-relative path, body)])`, and each
    /// symlink is `(example, link path, target)`.
    async fn fixture(
        store: &Store,
        examples: &[(&str, &[(&str, &str)])],
        symlinks: &[(&str, &str, &str)],
    ) -> String {
        fixture_with_reference(store, examples, symlinks, &[], &[]).await
    }

    /// Like [`fixture`], plus a `reference/` tree: each entry is
    /// `(scope-relative path, body)`, each symlink is `(path, target)`.
    async fn fixture_with_reference(
        store: &Store,
        examples: &[(&str, &[(&str, &str)])],
        symlinks: &[(&str, &str, &str)],
        reference: &[(&str, &str)],
        reference_symlinks: &[(&str, &str)],
    ) -> String {
        let src = tempfile::tempdir().unwrap();
        for template in Template::ALL {
            let dir = src.path().join(template.dir());
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("package.json"), "{}\n").unwrap();
        }
        for (name, files) in examples {
            let dir = src.path().join("examples").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            for (rel, body) in *files {
                let path = dir.join(rel);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, body).unwrap();
            }
        }
        for (name, link, target) in symlinks {
            let path = src.path().join("examples").join(name).join(link);
            std::os::unix::fs::symlink(target, &path).unwrap();
        }
        for (rel, body) in reference {
            let path = src.path().join("reference").join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        for (link, target) in reference_symlinks {
            let path = src.path().join("reference").join(link);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, &path).unwrap();
        }
        let author = [
            ("GIT_AUTHOR_NAME", "t"),
            ("GIT_AUTHOR_EMAIL", "t@example.com"),
            ("GIT_COMMITTER_NAME", "t"),
            ("GIT_COMMITTER_EMAIL", "t@example.com"),
        ];
        crate::templates::run_git(&["init", "-b", "main"], Some(src.path()), &[])
            .await
            .unwrap();
        crate::templates::run_git(&["add", "-A"], Some(src.path()), &[])
            .await
            .unwrap();
        crate::templates::run_git(&["commit", "-m", "seed"], Some(src.path()), &author)
            .await
            .unwrap();
        let sha = crate::templates::run_git(&["rev-parse", "HEAD"], Some(src.path()), &[])
            .await
            .unwrap()
            .trim()
            .to_string();
        let url = format!("file://{}", src.path().to_string_lossy());
        crate::templates::sync(store, &url, &sha).await.unwrap();
        sha
    }

    fn example_json(template: &str, title: &str, summary: &str) -> String {
        serde_json::json!({
            "name": "ignored-the-dir-name-wins",
            "title": title,
            "summary": summary,
            "template": template,
        })
        .to_string()
    }

    async fn two_example_state() -> McpState {
        let store = Store::memory();
        let json = example_json(
            "app",
            "List form",
            "A D1-backed list with add and complete.",
        );
        let blog_json = example_json("website", "Blog", "Content-collection posts.");
        fixture(
            &store,
            &[
                (
                    "list-form",
                    &[
                        ("example.json", json.as_str()),
                        ("README.md", "# List form\n\nCopy these files.\n"),
                        ("pages/list.tsx", "export default function List() {}\n"),
                        ("pages/list.server.ts", "export function load() {}\n"),
                    ],
                ),
                (
                    "blog",
                    &[
                        ("example.json", blog_json.as_str()),
                        ("README.md", "# Blog\n\nCopy these files.\n"),
                        ("src/content/hello.md", "# Hello\n"),
                    ],
                ),
            ],
            &[],
        )
        .await;
        tool_state(store).await
    }

    #[test]
    fn example_names_follow_the_contract() {
        assert!(is_valid_name("list-form"));
        assert!(is_valid_name("a0"));
        assert!(!is_valid_name(""));
        assert!(!is_valid_name("a"));
        assert!(!is_valid_name("Upper"));
        assert!(!is_valid_name("../x"));
        assert!(!is_valid_name("-lead"));
        assert!(!is_valid_name("trail-"));
        assert!(!is_valid_name(&"a".repeat(41)));
        assert!(is_valid_name(&format!("a{}b", "c".repeat(38))));
    }

    #[tokio::test]
    async fn list_returns_valid_examples_filtered_by_template() {
        let state = two_example_state().await;
        let dir = &state.delete_cfg.data_dir;
        let all = list(&state.store, dir, None).await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].name, "blog");
        assert_eq!(all[1].name, "list-form");
        assert_eq!(all[1].title, "List form");
        assert_eq!(all[1].summary, "A D1-backed list with add and complete.");
        assert_eq!(all[1].template, "app");
        let paths: Vec<_> = all[1].files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths, ["pages/list.server.ts", "pages/list.tsx"]);
        assert!(all[1].files.iter().all(|file| file.lines > 0));
        let app_only = list(&state.store, dir, Some(Template::App)).await.unwrap();
        assert_eq!(
            app_only
                .iter()
                .map(|example| example.name.as_str())
                .collect::<Vec<_>>(),
            ["list-form"]
        );
        let site_only = list(&state.store, dir, Some(Template::Website))
            .await
            .unwrap();
        assert_eq!(
            site_only
                .iter()
                .map(|example| example.name.as_str())
                .collect::<Vec<_>>(),
            ["blog"]
        );
    }

    #[tokio::test]
    async fn an_example_carrying_dependencies_is_skipped() {
        let store = Store::memory();
        let json = serde_json::json!({
            "name": "need",
            "title": "Need",
            "summary": "Wants a package.",
            "template": "app",
            "dependencies": {"some-pkg": "^1.0.0"},
        })
        .to_string();
        fixture(
            &store,
            &[(
                "need",
                &[
                    ("example.json", json.as_str()),
                    ("README.md", "# Need\n"),
                    ("pages/need.ts", "export const need = 1;\n"),
                ],
            )],
            &[],
        )
        .await;
        let state = tool_state(store).await;
        let dir = &state.delete_cfg.data_dir;
        assert!(list(&state.store, dir, None).await.unwrap().is_empty());
        assert!(get(&state.store, dir, "need").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn get_returns_the_readme_and_files() {
        let state = two_example_state().await;
        let example = get(&state.store, &state.delete_cfg.data_dir, "list-form")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(example.readme, "# List form\n\nCopy these files.\n");
        let paths: Vec<_> = example
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(paths, ["pages/list.server.ts", "pages/list.tsx"]);
        assert!(example
            .files
            .iter()
            .any(|file| file.path == "pages/list.tsx"
                && file.text == "export default function List() {}\n"));
    }

    #[tokio::test]
    async fn unknown_name_lists_the_valid_names() {
        let state = two_example_state().await;
        let ctx = Ctx {
            state: &state,
            principal: None,
            client_ip: None,
        };
        let err = examples_tool(
            ExamplesInput {
                name: Some("nope".to_string()),
                template: None,
                files: None,
            },
            &ctx,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "invalid_argument");
        assert!(
            err.message.contains("nope"),
            "names the unknown: {}",
            err.message
        );
        assert!(
            err.message.contains("list-form") && err.message.contains("blog"),
            "lists the valid: {}",
            err.message
        );
    }

    #[tokio::test]
    async fn invalid_names_are_refused_before_touching_the_store() {
        // The store was never vendored: anything past the name check would
        // fail as `internal`, not `invalid_argument`.
        let state = tool_state(Store::memory()).await;
        let ctx = Ctx {
            state: &state,
            principal: None,
            client_ip: None,
        };
        for bad in ["../x".to_string(), "Upper".to_string(), "a".repeat(41)] {
            let err = examples_tool(
                ExamplesInput {
                    name: Some(bad.clone()),
                    template: None,
                    files: None,
                },
                &ctx,
            )
            .await
            .unwrap_err();
            assert_eq!(err.code, "invalid_argument", "for {bad:?}");
        }
        // A well-formed but unknown name on an empty pin stays `invalid_argument`.
        let err = examples_tool(
            ExamplesInput {
                name: Some("list-form".to_string()),
                template: None,
                files: None,
            },
            &ctx,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "invalid_argument");
        assert!(err.message.contains("pick one of:"), "{}", err.message);
    }

    #[tokio::test]
    async fn a_symlinked_file_is_skipped() {
        let store = Store::memory();
        let json = example_json("app", "List form", "A D1-backed list.");
        fixture(
            &store,
            &[(
                "list-form",
                &[
                    ("example.json", json.as_str()),
                    ("README.md", "# List form\n"),
                    ("pages/list.tsx", "export default function List() {}\n"),
                ],
            )],
            &[("list-form", "pages/evil.tsx", "../list.server.ts")],
        )
        .await;
        let state = tool_state(store).await;
        let example = get(&state.store, &state.delete_cfg.data_dir, "list-form")
            .await
            .unwrap()
            .unwrap();
        let paths: Vec<_> = example
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(paths, ["pages/list.tsx"]);
    }

    #[tokio::test]
    async fn the_output_budget_truncates() {
        let store = Store::memory();
        let big = "x".repeat(60 * 1024);
        let json = example_json("app", "Big", "Four files past the budget.");
        fixture(
            &store,
            &[(
                "big",
                &[
                    ("example.json", json.as_str()),
                    ("README.md", "# Big\n"),
                    ("a.txt", big.as_str()),
                    ("b.txt", big.as_str()),
                    ("c.txt", big.as_str()),
                    ("d.txt", big.as_str()),
                ],
            )],
            &[],
        )
        .await;
        let state = tool_state(store).await;
        let ctx = Ctx {
            state: &state,
            principal: None,
            client_ip: None,
        };
        let value = examples_tool(
            ExamplesInput {
                name: Some("big".to_string()),
                template: None,
                files: Some(true),
            },
            &ctx,
        )
        .await
        .unwrap();
        let structured = &value["structuredContent"];
        assert_eq!(structured["truncated"], true);
        assert_eq!(structured["files"].as_array().unwrap().len(), 4);
        assert_eq!(structured["files"][3]["truncated"], true);
        let text = value["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("truncated at the 200 KB output budget"),
            "{text}"
        );
        assert!(text.starts_with("# Big\n"), "{text}");
        // Contents travel in the text block only, never duplicated.
        assert!(
            !text.contains("\"text\""),
            "no JSON envelope in the text block"
        );
        for entry in structured["files"].as_array().unwrap() {
            assert!(entry.get("text").is_none(), "no contents in structured");
        }
    }

    #[tokio::test]
    async fn without_files_lists_without_contents() {
        let state = two_example_state().await;
        let ctx = Ctx {
            state: &state,
            principal: None,
            client_ip: None,
        };
        let value = examples_tool(
            ExamplesInput {
                name: Some("list-form".to_string()),
                template: None,
                files: None,
            },
            &ctx,
        )
        .await
        .unwrap();
        let text = value["content"][0]["text"].as_str().unwrap();
        assert!(text.len() < 6 * 1024, "stays small: {}", text.len());
        assert!(text.contains("pages/list.tsx"), "{text}");
        assert!(
            !text.contains("export default function List"),
            "no file contents: {text}"
        );
        assert!(text.contains("add_example"), "{text}");
        let structured = &value["structuredContent"];
        assert_eq!(structured["name"], "list-form");
        assert_eq!(structured["requires"].as_array().unwrap().len(), 0);
        assert_eq!(structured["files"].as_array().unwrap().len(), 2);
        assert!(structured.get("readme").is_some());
        for entry in structured["files"].as_array().unwrap() {
            assert!(entry.get("text").is_none(), "no contents in structured");
        }
    }

    #[tokio::test]
    async fn a_pin_without_examples_gives_an_empty_list() {
        let store = Store::memory();
        crate::templates::vendor_test_templates(&store, &[("package.json", "{}\n")]).await;
        let state = tool_state(store).await;
        let dir = &state.delete_cfg.data_dir;
        assert!(list(&state.store, dir, None).await.unwrap().is_empty());
        assert!(get(&state.store, dir, "list-form").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn concurrent_first_calls_extract_once() {
        let store = Store::memory();
        let json = example_json("app", "List form", "A D1-backed list.");
        let sha = fixture(
            &store,
            &[(
                "list-form",
                &[
                    ("example.json", json.as_str()),
                    ("README.md", "# List form\n"),
                    ("pages/list.tsx", "export default function List() {}\n"),
                ],
            )],
            &[],
        )
        .await;
        let state = tool_state(store).await;
        let dir = state.delete_cfg.data_dir.clone();
        let (first, second) = tokio::join!(
            list(&state.store, &dir, None),
            list(&state.store, &dir, None)
        );
        let (first, second) = (first.unwrap(), second.unwrap());
        assert_eq!(first, second);
        assert_eq!(first.len(), 1);
        let mut entries: Vec<_> = std::fs::read_dir(dir.join("examples"))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        entries.sort_by_key(|entry| entry.file_name());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].file_name().to_string_lossy(), sha.as_str());
        assert!(entries[0].path().join("READY").is_file());
    }

    /// `packages` rejections use the canonical engine's messages word for
    /// word (vice bba7075 `loadExampleMeta`).
    #[test]
    fn packages_metadata_rejections_match_typescript() {
        let value = |json: serde_json::Value| check_packages_meta("need", &json);
        // Not an object.
        assert_eq!(
            value(serde_json::json!(["coatx"])),
            Err("example \"need\": example.json \"packages\" must be an object of package name to minimum version".to_string())
        );
        assert_eq!(
            value(serde_json::json!(">=1.0.0")),
            Err("example \"need\": example.json \"packages\" must be an object of package name to minimum version".to_string())
        );
        // Bad package name.
        assert_eq!(
            value(serde_json::json!({ "not a package": ">=1.0.0" })),
            Err("example \"need\": example.json \"packages\" has a bad package name \"not a package\"".to_string())
        );
        // Bad requirement: a caret range, and a non-string.
        assert_eq!(
            value(serde_json::json!({ "coatx": "^0.1.0" })),
            Err("example \"need\": example.json \"packages.coatx\" must be a \">=\" range or exact version, got \"^0.1.0\"".to_string())
        );
        assert_eq!(
            value(serde_json::json!({ "coatx": 5 })),
            Err("example \"need\": example.json \"packages.coatx\" must be a \">=\" range or exact version, got 5".to_string())
        );
        // Valid maps pass through untouched, including scoped names.
        assert_eq!(
            value(serde_json::json!({ "coatx": ">=0.1.0-beta.3", "@ilha/ui-sdk": "0.1.0-beta.1" })),
            Ok(BTreeMap::from([
                ("@ilha/ui-sdk".to_string(), "0.1.0-beta.1".to_string()),
                ("coatx".to_string(), ">=0.1.0-beta.3".to_string()),
            ]))
        );
        // Absent means no minimums.
        assert_eq!(value(serde_json::Value::Null), Ok(BTreeMap::new()));
    }

    /// A synthetic bundle with `reference/`: index, component, unknown and
    /// traversal lookups.
    async fn reference_state() -> McpState {
        let store = Store::memory();
        fixture_with_reference(
            &store,
            &[],
            &[],
            &[
                ("coatx/index.md", "# coatx\n\nRecipes.\n"),
                ("coatx/button.md", "# button\n\nA button.\n"),
                ("ui-sdk/index.md", "# ui-sdk\n\nWidgets.\n"),
                ("ui-sdk/dialog.md", "# dialog\n\nA dialog.\n"),
            ],
            &[("coatx/link.md", "button.md")],
        )
        .await;
        tool_state(store).await
    }

    #[tokio::test]
    async fn reference_serves_index_and_component() {
        let state = reference_state().await;
        let dir = &state.delete_cfg.data_dir;
        let index = reference(&state.store, dir, "coatx", None).await.unwrap();
        assert_eq!(index, Reference::Found("# coatx\n\nRecipes.\n".to_string()));
        let page = reference(&state.store, dir, "coatx", Some("button"))
            .await
            .unwrap();
        assert_eq!(
            page,
            Reference::Found("# button\n\nA button.\n".to_string())
        );
        let ui = reference(&state.store, dir, "ui-sdk", Some("dialog"))
            .await
            .unwrap();
        assert_eq!(ui, Reference::Found("# dialog\n\nA dialog.\n".to_string()));
        assert_eq!(
            valid_reference_names(&state.store, dir, "coatx")
                .await
                .unwrap(),
            vec!["button".to_string()]
        );
    }

    #[tokio::test]
    async fn reference_unknown_name_lists_valid() {
        let state = reference_state().await;
        let dir = &state.delete_cfg.data_dir;
        let unknown = reference(&state.store, dir, "coatx", Some("nope"))
            .await
            .unwrap();
        assert_eq!(
            unknown,
            Reference::UnknownName {
                scope: "coatx".to_string(),
                valid: vec!["button".to_string()],
            }
        );
        // Traversal never touches the filesystem: it reads as unknown.
        for bad in ["../x", "a/b", "-lead"] {
            let refused = reference(&state.store, dir, "coatx", Some(bad))
                .await
                .unwrap();
            assert!(
                matches!(refused, Reference::UnknownName { .. }),
                "{bad:?} escaped validation"
            );
        }
        // A symlinked entry never resolves.
        let linked = reference(&state.store, dir, "coatx", Some("link"))
            .await
            .unwrap();
        assert!(
            matches!(linked, Reference::UnknownName { .. }),
            "symlinked entry resolved"
        );
    }

    #[tokio::test]
    async fn reference_oversized_file_reads_as_unknown() {
        let store = Store::memory();
        let big = "x".repeat((MAX_EXAMPLE_FILE_BYTES + 1) as usize);
        fixture_with_reference(
            &store,
            &[],
            &[],
            &[
                ("coatx/index.md", "# coatx\n"),
                ("coatx/big.md", big.as_str()),
            ],
            &[],
        )
        .await;
        let state = tool_state(store).await;
        let dir = &state.delete_cfg.data_dir;
        let big = reference(&state.store, dir, "coatx", Some("big"))
            .await
            .unwrap();
        assert!(matches!(big, Reference::UnknownName { .. }));
    }

    #[tokio::test]
    async fn reference_missing_dir_refuses_cleanly() {
        let store = Store::memory();
        fixture(&store, &[], &[]).await;
        let state = tool_state(store).await;
        let dir = &state.delete_cfg.data_dir;
        // The pin carries no `reference/`: examples still serve (empty).
        assert_eq!(list(&state.store, dir, None).await.unwrap(), Vec::new());
        assert_eq!(
            reference(&state.store, dir, "coatx", None).await.unwrap(),
            Reference::NoReference
        );
        assert_eq!(
            reference(&state.store, dir, "coatx", Some("button"))
                .await
                .unwrap(),
            Reference::NoReference
        );
    }

    #[tokio::test]
    async fn reference_cache_upgrade_rebuilds_old_ready_dirs() {
        let state = reference_state().await;
        let dir = state.delete_cfg.data_dir.clone();
        // Extract once so the sha's cache dir exists, then strip the new
        // sentinel: the next lookup must rebuild, not hide `reference/`.
        let _ = reference(&state.store, &dir, "coatx", None).await.unwrap();
        let sha_dirs: Vec<_> = std::fs::read_dir(dir.join("examples"))
            .unwrap()
            .flatten()
            .filter(|entry| entry.path().join(REFERENCE_READY).is_file())
            .collect();
        assert_eq!(sha_dirs.len(), 1);
        std::fs::remove_file(sha_dirs[0].path().join(REFERENCE_READY)).unwrap();
        let page = reference(&state.store, &dir, "ui-sdk", Some("dialog"))
            .await
            .unwrap();
        assert_eq!(
            page,
            Reference::Found("# dialog\n\nA dialog.\n".to_string())
        );
        assert!(sha_dirs[0].path().join(REFERENCE_READY).is_file());
    }

    #[tokio::test]
    async fn reference_cache_concurrent_upgraders_and_readers_all_succeed() {
        let state = reference_state().await;
        let dir = state.delete_cfg.data_dir.clone();
        // Prime the cache, then strip the new sentinel: every task below
        // races the same upgrade.
        let _ = reference(&state.store, &dir, "coatx", None).await.unwrap();
        let sha_dirs: Vec<_> = std::fs::read_dir(dir.join("examples"))
            .unwrap()
            .flatten()
            .filter(|entry| entry.path().join(REFERENCE_READY).is_file())
            .collect();
        assert_eq!(sha_dirs.len(), 1);
        let sha = sha_dirs[0].file_name();
        std::fs::remove_file(sha_dirs[0].path().join(REFERENCE_READY)).unwrap();

        let (coatx, dialog, listed, button, listed_again, widgets) = tokio::join!(
            reference(&state.store, &dir, "coatx", None),
            reference(&state.store, &dir, "ui-sdk", Some("dialog")),
            list(&state.store, &dir, None),
            reference(&state.store, &dir, "coatx", Some("button")),
            list(&state.store, &dir, None),
            reference(&state.store, &dir, "ui-sdk", None),
        );
        assert_eq!(
            coatx.unwrap(),
            Reference::Found("# coatx\n\nRecipes.\n".to_string())
        );
        assert_eq!(
            dialog.unwrap(),
            Reference::Found("# dialog\n\nA dialog.\n".to_string())
        );
        assert_eq!(
            button.unwrap(),
            Reference::Found("# button\n\nA button.\n".to_string())
        );
        assert_eq!(
            widgets.unwrap(),
            Reference::Found("# ui-sdk\n\nWidgets.\n".to_string())
        );
        let listed = listed.unwrap();
        assert_eq!(listed, listed_again.unwrap());

        // The final cache is complete: exactly the sha dir, both markers,
        // and no retired leftover.
        let entries: Vec<_> = std::fs::read_dir(dir.join("examples"))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(entries.len(), 1, "retired dirs must be deleted");
        assert_eq!(entries[0].file_name(), sha);
        assert!(entries[0].path().join(READY).is_file());
        assert!(entries[0].path().join(REFERENCE_READY).is_file());
    }
}
