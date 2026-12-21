//! Test-only functional in-memory Noite `/api/v1` stub.
//!
//! It behaves like a tiny Noite server: projects with labels and
//! idempotent creates, a git object store (real blob/tree/commit SHA-1s,
//! CAS'd `parent` commits, `expectBlob` pins, draft refs, promote,
//! rollback), tree/file/search/history/commit-detail/diff/archive reads
//! over the stored trees, deployment attempts per surface (production
//! attempts queue `serving` the moment `main` moves), preview targets,
//! build-only runs, env/secrets, domains, limits/state/settings,
//! look-tokens, D1 over per-database in-memory SQLite pools, R2 objects,
//! Durable Object class names, error issues, and the canned hosted
//! logs/metrics reads. Unknown project ids auto-vivify as empty projects
//! so raw-SQL fixture rows can point at a hosted id directly.
//!
//! `McpState::for_tests` spawns one of these per test state (on its own
//! runtime thread) so tool/console tests exercise the hosted paths end
//! to end without a live Noite; the `noite_mcp_stage_ship_round_trip`
//! test stays the live contract check.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use base64::Engine as _;
use serde_json::{json, Value};
use sqlx::sqlite::SqlitePool;
use sqlx::{Column, Row};

/// The seed sha the old create-path stub returned for every commit.
/// Kept for compatibility; real commits now hash their actual tree.
pub(crate) const SEED_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn err(status: StatusCode, code: &str, message: &str) -> axum::response::Response {
    (status, Json(json!({"code": code, "message": message}))).into_response()
}

fn not_found(message: &str) -> axum::response::Response {
    err(StatusCode::NOT_FOUND, "not_found", message)
}

fn conflict(code: &str, message: &str) -> axum::response::Response {
    err(StatusCode::CONFLICT, code, message)
}

// ---------------------------------------------------------------------------
// SHA-1 (git object ids) — small self-contained implementation.
// ---------------------------------------------------------------------------

fn sha1_hex(data: &[u8]) -> String {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

fn blob_id(bytes: &[u8]) -> String {
    let mut data = format!("blob {}\0", bytes.len()).into_bytes();
    data.extend_from_slice(bytes);
    sha1_hex(&data)
}

/// The git tree object id for a flat path → bytes tree (mode 100644).
#[allow(clippy::type_complexity)]
fn tree_id(tree: &BTreeMap<String, Vec<u8>>) -> String {
    fn rec(entries: &[(Vec<String>, &[u8])]) -> String {
        // Group by first component: files and subdirectories, git order
        // (names compare with a trailing '/' for trees).
        let mut files: Vec<(&String, &[u8])> = Vec::new();
        let mut dirs: BTreeMap<String, Vec<(Vec<String>, &[u8])>> = BTreeMap::new();
        for (parts, bytes) in entries {
            if parts.len() == 1 {
                files.push((&parts[0], bytes));
            } else {
                dirs.entry(parts[0].clone())
                    .or_default()
                    .push((parts[1..].to_vec(), bytes));
            }
        }
        let mut raw: Vec<(String, Vec<u8>)> = Vec::new();
        for (name, bytes) in &files {
            let id = blob_id(bytes);
            let mut line = format!("100644 {name}\0").into_bytes();
            line.extend(hex_bytes(&id));
            raw.push(((*name).clone(), line));
        }
        for (name, sub) in &dirs {
            let id = rec(sub);
            let mut line = format!("40000 {name}\0").into_bytes();
            line.extend(hex_bytes(&id));
            raw.push((format!("{name}/"), line));
        }
        raw.sort_by(|a, b| a.0.cmp(&b.0));
        let body: Vec<u8> = raw.into_iter().flat_map(|(_, line)| line).collect();
        let mut data = format!("tree {}\0", body.len()).into_bytes();
        data.extend_from_slice(&body);
        sha1_hex(&data)
    }
    if tree.is_empty() {
        return sha1_hex(b"tree 0\0");
    }
    let entries: Vec<(Vec<String>, &[u8])> = tree
        .iter()
        .map(|(p, b)| (p.split('/').map(str::to_string).collect(), b.as_slice()))
        .collect();
    rec(&entries)
}

fn hex_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap_or(0))
        .collect()
}

fn commit_id(
    tree: &BTreeMap<String, Vec<u8>>,
    parents: &[String],
    author_name: &str,
    author_email: &str,
    at: i64,
    message: &str,
) -> String {
    let mut body = format!("tree {}\n", tree_id(tree));
    for p in parents {
        body.push_str(&format!("parent {p}\n"));
    }
    body.push_str(&format!(
        "author {author_name} <{author_email}> {at} +0000\ncommitter {author_name} <{author_email}> {at} +0000\n\n{}
",
        message.trim_end()
    ));
    let mut data = format!("commit {}\0", body.len()).into_bytes();
    data.extend_from_slice(body.as_bytes());
    sha1_hex(&data)
}

fn is_binary(bytes: &[u8]) -> bool {
    bytes.contains(&0) || std::str::from_utf8(bytes).is_err()
}

// ---------------------------------------------------------------------------
// Unified diff (LCS over lines, 3 lines of context).
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq)]
enum Op {
    Ctx(String),
    Del(String),
    Add(String),
}

fn diff_ops(old: &[&str], new: &[&str]) -> Vec<Op> {
    if old.len() + new.len() > 4000 {
        // Coarse fallback for very large files: counts stay sane.
        let mut ops: Vec<Op> = old.iter().map(|l| Op::Del(l.to_string())).collect();
        ops.extend(new.iter().map(|l| Op::Add(l.to_string())));
        return ops;
    }
    let (n, m) = (old.len(), new.len());
    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if old[i] == new[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    let mut ops = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if old[i] == new[j] {
            ops.push(Op::Ctx(old[i].to_string()));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            ops.push(Op::Del(old[i].to_string()));
            i += 1;
        } else {
            ops.push(Op::Add(new[j].to_string()));
            j += 1;
        }
    }
    while i < n {
        ops.push(Op::Del(old[i].to_string()));
        i += 1;
    }
    while j < m {
        ops.push(Op::Add(new[j].to_string()));
        j += 1;
    }
    ops
}

fn unified_hunks(ops: &[Op], old_start_file: usize) -> String {
    // old_start_file: 1-based line number of ops[0] in the old file (1).
    let _ = old_start_file;
    let change_idx: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, op)| !matches!(op, Op::Ctx(_)))
        .map(|(i, _)| i)
        .collect();
    if change_idx.is_empty() {
        return String::new();
    }
    // Group changes whose context windows (3) touch or overlap.
    let mut groups: Vec<(usize, usize)> = Vec::new();
    let (mut gs, mut ge) = (change_idx[0].saturating_sub(3), change_idx[0] + 4);
    for &ci in &change_idx[1..] {
        if ci.saturating_sub(3) <= ge {
            ge = (ci + 4).min(ops.len());
        } else {
            groups.push((gs, ge.min(ops.len())));
            gs = ci.saturating_sub(3);
            ge = ci + 4;
        }
    }
    groups.push((gs, ge.min(ops.len())));
    // Prefix counts of old/new lines consumed before each op index.
    let mut old_before = vec![0usize; ops.len() + 1];
    let mut new_before = vec![0usize; ops.len() + 1];
    for (i, op) in ops.iter().enumerate() {
        old_before[i + 1] = old_before[i] + if matches!(op, Op::Add(_)) { 0 } else { 1 };
        new_before[i + 1] = new_before[i] + if matches!(op, Op::Del(_)) { 0 } else { 1 };
    }
    let mut out = String::new();
    for (s, e) in groups {
        let old_len = old_before[e] - old_before[s];
        let new_len = new_before[e] - new_before[s];
        let old_start = if old_len == 0 {
            old_before[s]
        } else {
            old_before[s] + 1
        };
        let new_start = if new_len == 0 {
            new_before[s]
        } else {
            new_before[s] + 1
        };
        out.push_str(&format!(
            "@@ -{old_start},{old_len} +{new_start},{new_len} @@\n"
        ));
        for op in &ops[s..e] {
            match op {
                Op::Ctx(l) => out.push_str(&format!(" {l}\n")),
                Op::Del(l) => out.push_str(&format!("-{l}\n")),
                Op::Add(l) => out.push_str(&format!("+{l}\n")),
            }
        }
    }
    out
}

/// Changed files + patch between two trees (wire `files` entries and text).
fn tree_diff(
    old: &BTreeMap<String, Vec<u8>>,
    new: &BTreeMap<String, Vec<u8>>,
) -> (Vec<Value>, String) {
    let mut files: Vec<Value> = Vec::new();
    let mut patch = String::new();
    let old_paths: HashSet<&String> = old.keys().collect();
    let new_paths: HashSet<&String> = new.keys().collect();
    // Rename pairing: identical content moved.
    let mut renamed_from: HashSet<String> = HashSet::new();
    let mut renamed_to: HashMap<String, String> = HashMap::new(); // new -> old
    let deleted: Vec<&String> = old_paths.difference(&new_paths).copied().collect();
    let added: Vec<&String> = new_paths.difference(&old_paths).copied().collect();
    let mut used_added: HashSet<String> = HashSet::new();
    for d in &deleted {
        if let Some(a) = added.iter().find(|a| {
            !used_added.contains(a.as_str()) && new.get(a.as_str()) == old.get(d.as_str())
        }) {
            used_added.insert((*a).clone());
            renamed_from.insert((*d).clone());
            renamed_to.insert((*a).clone(), (*d).clone());
        }
    }
    let mut all: Vec<String> = old_paths.union(&new_paths).map(|s| (*s).clone()).collect();
    all.sort();
    for path in all {
        if let Some(old_path) = renamed_to.get(&path) {
            files.push(json!({"path": path, "status": "renamed", "additions": 0, "deletions": 0}));
            patch.push_str(&format!(
                "diff --git a/{old_path} b/{path}\nsimilarity index 100%\nrename from {old_path}\nrename to {path}\n"
            ));
            continue;
        }
        if renamed_from.contains(&path) {
            continue;
        }
        let old_bytes = old.get(&path);
        let new_bytes = new.get(&path);
        if old_bytes == new_bytes {
            continue;
        }
        let (status, old_disp, new_disp) = match (old_bytes, new_bytes) {
            (None, Some(_)) => ("added", "/dev/null".to_string(), format!("b/{path}")),
            (Some(_), None) => ("deleted", format!("a/{path}"), "/dev/null".to_string()),
            _ => ("modified", format!("a/{path}"), format!("b/{path}")),
        };
        let binary =
            old_bytes.is_some_and(|b| is_binary(b)) || new_bytes.is_some_and(|b| is_binary(b));
        let old_text = old_bytes.and_then(|b| std::str::from_utf8(b).ok());
        let new_text = new_bytes.and_then(|b| std::str::from_utf8(b).ok());
        let old_lines: Vec<&str> = old_text.map(|t| t.lines().collect()).unwrap_or_default();
        let new_lines: Vec<&str> = new_text.map(|t| t.lines().collect()).unwrap_or_default();
        let ops = if binary {
            Vec::new()
        } else {
            diff_ops(&old_lines, &new_lines)
        };
        let additions = ops.iter().filter(|o| matches!(o, Op::Add(_))).count() as i64;
        let deletions = ops.iter().filter(|o| matches!(o, Op::Del(_))).count() as i64;
        if binary {
            files.push(
                json!({"path": path, "status": status, "additions": null, "deletions": null}),
            );
            let bin_old = if status == "added" {
                "/dev/null".to_string()
            } else {
                format!("a/{path}")
            };
            let bin_new = if status == "deleted" {
                "/dev/null".to_string()
            } else {
                format!("b/{path}")
            };
            patch.push_str(&format!(
                "diff --git a/{path} b/{path}\nBinary files {bin_old} and {bin_new} differ\n",
            ));
        } else {
            files.push(json!({"path": path, "status": status, "additions": additions, "deletions": deletions}));
            patch.push_str(&format!(
                "diff --git a/{path} b/{path}\n--- {old_disp}\n+++ {new_disp}\n{}",
                unified_hunks(&ops, 1)
            ));
        }
    }
    (files, patch)
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct CommitRec {
    sha: String,
    parents: Vec<String>,
    author_name: String,
    author_email: String,
    authored_at: i64,
    message: String,
    tree: BTreeMap<String, Vec<u8>>,
}

#[derive(Clone)]
struct DeployRec {
    id: String,
    sha: String,
    status: String,
    source_ref: String,
    target_id: String,
}

#[derive(Clone)]
struct BuildRec {
    id: String,
    sha: String,
    status: String,
    log: String,
}

#[derive(Clone)]
struct EnvRec {
    name: String,
    value: String,
    secret: bool,
    updated_at: String,
}

#[derive(Clone)]
struct DomainRec {
    hostname: String,
    status: String,
    verified_at: Option<String>,
    token: String,
}

#[derive(Clone)]
struct R2Rec {
    bytes: Vec<u8>,
    content_type: Option<String>,
    last_modified: String,
}

#[derive(Clone)]
struct IssueRec {
    fingerprint: String,
    message: String,
    culprit: String,
    source: String,
    count: i64,
    first_seen_us: i64,
    last_seen_us: i64,
    status: String,
    regressed: bool,
    status_at_us: Option<i64>,
    hourly: [i64; 24],
    events: Vec<Value>,
}

#[derive(Clone)]
struct SnapshotRec {
    id: String,
    project_id: String,
    database: String,
    note: String,
    created_at: String,
    sql: String,
}

struct Project {
    id: String,
    slug: String,
    labels: HashMap<String, String>,
    commits: HashMap<String, CommitRec>,
    main_tip: Option<String>,
    serving_sha: Option<String>,
    drafts: HashMap<String, String>,
    idem_commits: HashMap<String, String>,
    idem_promote: HashMap<String, String>,
    idem_deploy: HashMap<String, String>,
    idem_builds: HashMap<String, String>,
    deployments: Vec<DeployRec>,
    previews: HashMap<String, String>, // target_id -> source_ref
    preview_by_source: HashMap<String, String>,
    builds: HashMap<String, BuildRec>,
    limits: Value,
    state: String,
    browser_telemetry: bool,
    env: Vec<EnvRec>,
    domains: Vec<DomainRec>,
    dbs: HashMap<String, SqlitePool>,
    r2: HashMap<String, BTreeMap<String, R2Rec>>,
    do_classes: Vec<String>,
    issues: Vec<IssueRec>,
    seeded_logs: Vec<(i64, i64, String, String)>, // seq, ts_us, stream, body
}

impl Project {
    fn new(id: String, slug: String, labels: HashMap<String, String>) -> Self {
        Self {
            id,
            slug,
            labels,
            commits: HashMap::new(),
            main_tip: None,
            serving_sha: None,
            drafts: HashMap::new(),
            idem_commits: HashMap::new(),
            idem_promote: HashMap::new(),
            idem_deploy: HashMap::new(),
            idem_builds: HashMap::new(),
            deployments: Vec::new(),
            previews: HashMap::new(),
            preview_by_source: HashMap::new(),
            builds: HashMap::new(),
            limits: json!({
                "monthlyCap": 0,
                "logRetentionDays": 1,
                "backupsKeep": 3,
                "sleepAfterS": 900,
                "indexPolicy": "noindex"
            }),
            state: "active".to_string(),
            browser_telemetry: true,
            env: Vec::new(),
            domains: Vec::new(),
            dbs: HashMap::new(),
            r2: HashMap::new(),
            do_classes: Vec::new(),
            issues: Vec::new(),
            seeded_logs: Vec::new(),
        }
    }

    fn resolve(&self, rev: Option<&str>) -> Option<String> {
        let rev = rev?;
        if self.commits.contains_key(rev) {
            return Some(rev.to_string());
        }
        match rev {
            "main" | "HEAD" | "refs/heads/main" => return self.main_tip.clone(),
            _ => {}
        }
        if let Some(draft) = rev.strip_prefix("refs/drafts/") {
            return self.drafts.get(draft).cloned();
        }
        if let Some(sha) = self.drafts.get(rev) {
            return Some(sha.clone());
        }
        if rev.len() >= 4 {
            let hits: Vec<&String> = self
                .commits
                .keys()
                .filter(|sha| sha.starts_with(rev))
                .collect();
            if hits.len() == 1 {
                return Some(hits[0].clone());
            }
        }
        None
    }

    fn head_tree(&self) -> Option<&BTreeMap<String, Vec<u8>>> {
        self.main_tip
            .as_ref()
            .and_then(|sha| self.commits.get(sha))
            .map(|c| &c.tree)
    }

    /// The nearest common ancestor of two commits (breadth-first from
    /// `head_sha`, so a linear or draft branch lands on its fork point).
    fn merge_base(&self, base_sha: &str, head_sha: &str) -> Option<String> {
        let mut ancestors = HashSet::new();
        let mut stack = vec![base_sha.to_string()];
        while let Some(sha) = stack.pop() {
            if !ancestors.insert(sha.clone()) {
                continue;
            }
            if let Some(commit) = self.commits.get(&sha) {
                for parent in &commit.parents {
                    stack.push(parent.clone());
                }
            }
        }
        let mut queue = VecDeque::from([head_sha.to_string()]);
        let mut seen = HashSet::new();
        while let Some(sha) = queue.pop_front() {
            if !seen.insert(sha.clone()) {
                continue;
            }
            if ancestors.contains(&sha) {
                return Some(sha);
            }
            if let Some(commit) = self.commits.get(&sha) {
                for parent in &commit.parents {
                    queue.push_back(parent.clone());
                }
            }
        }
        None
    }

    fn queue_deploy(&mut self, sha: &str, source_ref: &str, target_id: &str) -> String {
        let id = format!("dep-{}", self.deployments.len() + 1);
        self.deployments.push(DeployRec {
            id: id.clone(),
            sha: sha.to_string(),
            status: "serving".to_string(),
            source_ref: source_ref.to_string(),
            target_id: target_id.to_string(),
        });
        id
    }

    fn queue_production(&mut self, sha: &str) -> String {
        self.serving_sha = Some(sha.to_string());
        self.queue_deploy(sha, "production", "prod")
    }

    /// Database names derived from wrangler config in the main tree.
    fn config_databases(&self) -> Vec<String> {
        let mut out = Vec::new();
        let Some(tree) = self.head_tree() else {
            return out;
        };
        for (path, bytes) in tree {
            let name = path.rsplit('/').next().unwrap_or(path);
            if !(name.starts_with("wrangler") || name.contains("void.config")) {
                continue;
            }
            let Ok(text) = std::str::from_utf8(bytes) else {
                continue;
            };
            if name.ends_with(".json") {
                if let Ok(value) = serde_json::from_str::<Value>(text) {
                    collect_config_names(&value, "d1_databases", &mut out);
                    collect_config_names(&value, "r2_buckets", &mut out);
                }
            } else {
                for line in text.lines() {
                    let line = line.trim();
                    if let Some(rest) = line.strip_prefix("binding") {
                        if let Some((_, v)) = rest.split_once('=') {
                            let v = v.trim().trim_matches('"').trim();
                            if !v.is_empty() {
                                out.push(v.to_string());
                            }
                        }
                    }
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }
}

fn collect_config_names(value: &Value, key: &str, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if k == key {
                    if let Value::Array(items) = v {
                        for item in items {
                            if let Some(binding) = item.get("binding").and_then(Value::as_str) {
                                out.push(binding.to_string());
                            }
                        }
                    }
                } else {
                    collect_config_names(v, key, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_config_names(item, key, out);
            }
        }
        _ => {}
    }
}

#[derive(Default)]
struct Inner {
    projects: HashMap<String, Project>,
    idem_projects: HashMap<String, String>,
    next_project: usize,
    clock: i64,
    next_snapshot: usize,
    snapshots: Vec<SnapshotRec>,
}

impl Inner {
    fn project_or_create(&mut self, id: &str) -> &mut Project {
        self.projects
            .entry(id.to_string())
            .or_insert_with(|| Project::new(id.to_string(), id.to_string(), HashMap::new()))
    }

    fn tick(&mut self) -> i64 {
        if self.clock == 0 {
            self.clock = 1_700_000_000;
        }
        self.clock += 1;
        self.clock
    }
}

/// One grant minted through the stub: its bearer, project and scopes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MintedGrant {
    pub(crate) bearer: String,
    pub(crate) project_id: String,
    pub(crate) scopes: Vec<String>,
}

/// What the create path and tests did against the stub.
#[derive(Default)]
pub(crate) struct StubState {
    projects_created: AtomicUsize,
    commits: AtomicUsize,
    deleted: tokio::sync::Mutex<Vec<String>>,
    fail_commits: AtomicBool,
    fail_observe: AtomicBool,
    build_failure: tokio::sync::Mutex<Option<String>>,
    observe_queries: tokio::sync::Mutex<Vec<String>>,
    pause_next_project: AtomicBool,
    project_reached: tokio::sync::Notify,
    project_release: tokio::sync::Notify,
    /// `(project id, authorization, body)` per look-token mint, in order.
    look_mints: tokio::sync::Mutex<Vec<(String, String, String)>>,
    next_grant: AtomicUsize,
    /// Grants minted through `/api/v1/grants`, in order.
    grants: tokio::sync::Mutex<Vec<MintedGrant>>,
    inner: tokio::sync::Mutex<Inner>,
}

impl StubState {
    /// How many project-create requests the stub served.
    pub(crate) fn projects_created(&self) -> usize {
        self.projects_created.load(Ordering::SeqCst)
    }

    /// How many new commits it landed (idempotent replays excluded).
    pub(crate) fn commits(&self) -> usize {
        self.commits.load(Ordering::SeqCst)
    }

    /// Project ids it deleted, in order.
    pub(crate) async fn deleted(&self) -> Vec<String> {
        self.deleted.lock().await.clone()
    }

    /// Every look-token mint the stub served, in order.
    pub(crate) async fn look_mints(&self) -> Vec<(String, String, String)> {
        self.look_mints.lock().await.clone()
    }

    /// Every grant minted through `/api/v1/grants`, in order.
    pub(crate) async fn minted_grants(&self) -> Vec<MintedGrant> {
        self.grants.lock().await.clone()
    }

    /// Make the next commit fail, so the create's seed-failure cleanup runs.
    pub(crate) fn fail_commits(&self) {
        self.fail_commits.store(true, Ordering::SeqCst);
    }

    /// Make the hosted log/metrics reads fail with a 500.
    pub(crate) fn fail_observe(&self) {
        self.fail_observe.store(true, Ordering::SeqCst);
    }

    /// Every `logs/entries` + `metrics/summary` raw query string, in order.
    pub(crate) async fn observe_queries(&self) -> Vec<String> {
        self.observe_queries.lock().await.clone()
    }

    /// Let commits succeed again (a retry after a failed create).
    pub(crate) fn allow_commits(&self) {
        self.fail_commits.store(false, Ordering::SeqCst);
    }

    /// Hold the next project create inside its handler.
    pub(crate) fn pause_next_project(&self) {
        self.pause_next_project.store(true, Ordering::SeqCst);
    }

    /// Resolve once the paused project create is in its handler.
    pub(crate) async fn wait_project_paused(&self) {
        self.project_reached.notified().await;
    }

    /// Let the paused project create answer.
    pub(crate) fn release_project(&self) {
        self.project_release.notify_one();
    }

    /// Make subsequently created builds fail with `log` as their log
    /// (the hosted `check` diagnostics source).
    pub(crate) async fn fail_builds(&self, log: &str) {
        *self.build_failure.lock().await = Some(log.to_string());
    }

    /// Seed one error issue on a project (hosted `errors` reads).
    pub(crate) async fn seed_issue(&self, project_id: &str, issue: Value) {
        let mut inner = self.inner.lock().await;
        let project = inner.project_or_create(project_id);
        let get_str = |k: &str, d: &str| {
            issue
                .get(k)
                .and_then(Value::as_str)
                .unwrap_or(d)
                .to_string()
        };
        let get_i64 = |k: &str, d: i64| issue.get(k).and_then(Value::as_i64).unwrap_or(d);
        let hourly: Vec<i64> = issue
            .get("hourly")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        let mut hourly24 = [0i64; 24];
        for (i, v) in hourly.into_iter().take(24).enumerate() {
            hourly24[i] = v;
        }
        project.issues.push(IssueRec {
            fingerprint: get_str("fingerprint", "fp-1"),
            message: get_str("message", "boom"),
            culprit: get_str("culprit", ""),
            source: get_str("source", "server"),
            count: get_i64("count", 1),
            first_seen_us: get_i64("firstSeenUs", 1_700_000_000_000_000),
            last_seen_us: get_i64("lastSeenUs", 1_700_000_000_000_000),
            status: get_str("status", "open"),
            regressed: issue
                .get("regressed")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            status_at_us: issue.get("statusAtUs").and_then(Value::as_i64),
            hourly: hourly24,
            events: issue
                .get("events")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        });
    }

    /// Append one entry to a project's log journal.
    pub(crate) async fn append_log(
        &self,
        project_id: &str,
        seq: i64,
        ts_us: i64,
        stream: &str,
        body: &str,
    ) {
        let mut inner = self.inner.lock().await;
        inner.project_or_create(project_id).seeded_logs.push((
            seq,
            ts_us,
            stream.to_string(),
            body.to_string(),
        ));
    }

    /// Seed or update one env row (`updated_at` is an ISO-8601 string).
    pub(crate) async fn seed_env(
        &self,
        project_id: &str,
        name: &str,
        value: &str,
        secret: bool,
        updated_at: &str,
    ) {
        let mut inner = self.inner.lock().await;
        let project = inner.project_or_create(project_id);
        if let Some(e) = project.env.iter_mut().find(|e| e.name == name) {
            e.value = value.to_string();
            e.secret = secret;
            e.updated_at = updated_at.to_string();
        } else {
            project.env.push(EnvRec {
                name: name.to_string(),
                value: value.to_string(),
                secret,
                updated_at: updated_at.to_string(),
            });
        }
    }

    /// Execute SQL on one project's named in-memory D1 database.
    pub(crate) async fn seed_d1_sql(&self, project_id: &str, database: &str, sql: &str) {
        let mut inner = self.inner.lock().await;
        let pool = db_pool(&mut inner, project_id, database).await;
        for stmt in sql.split(';') {
            let stmt = stmt.trim();
            if stmt.is_empty() {
                continue;
            }
            sqlx::query(sqlx::AssertSqlSafe(stmt.to_string()))
                .execute(&pool)
                .await
                .expect("seed d1 sql");
        }
    }

    /// Name one Durable Object class on a project.
    pub(crate) async fn seed_do_class(&self, project_id: &str, class: &str) {
        let mut inner = self.inner.lock().await;
        inner
            .project_or_create(project_id)
            .do_classes
            .push(class.to_string());
    }

    /// Create an empty project with this id (a row that names a hosted
    /// project the test never provisioned through the API).
    pub(crate) async fn seed_project(&self, project_id: &str) {
        self.inner.lock().await.project_or_create(project_id);
    }

    /// Whether a project with this id currently exists in the stub.
    pub(crate) async fn has_project(&self, project_id: &str) -> bool {
        self.inner.lock().await.projects.contains_key(project_id)
    }

    /// Seed or update one domain claim on a project.
    pub(crate) async fn seed_domain(&self, project_id: &str, hostname: &str, status: &str) {
        let mut inner = self.inner.lock().await;
        let project = inner.project_or_create(project_id);
        if let Some(d) = project.domains.iter_mut().find(|d| d.hostname == hostname) {
            d.status = status.to_string();
            if status == "verified" {
                d.verified_at = Some(now_iso());
            }
        } else {
            project.domains.push(DomainRec {
                hostname: hostname.to_string(),
                status: status.to_string(),
                verified_at: (status == "verified").then(now_iso),
                token: format!("stub-txt-{hostname}"),
            });
        }
    }

    /// `(name, updated_at)` per env row on a project.
    pub(crate) async fn env_rows(&self, project_id: &str) -> Vec<(String, String)> {
        let inner = self.inner.lock().await;
        inner
            .projects
            .get(project_id)
            .map(|p| {
                p.env
                    .iter()
                    .map(|e| (e.name.clone(), e.updated_at.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// The state behind a spawned stub base URL, so tests that only hold an
/// `McpState` can still seed the stub its client points at.
static REGISTRY: std::sync::LazyLock<std::sync::Mutex<HashMap<String, Arc<StubState>>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

pub(crate) fn lookup(base: &str) -> Option<Arc<StubState>> {
    REGISTRY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(base.trim_end_matches('/'))
        .cloned()
}

fn register(base: &str, state: &Arc<StubState>) {
    REGISTRY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(base.trim_end_matches('/').to_string(), state.clone());
}

/// A running stub: its base URL and recorded state.
pub(crate) struct NoiteStub {
    pub(crate) base: String,
    pub(crate) state: Arc<StubState>,
}

fn router(state: Arc<StubState>) -> Router {
    Router::new()
        .route("/ready", get(|| async { Json(json!({})) }))
        .route("/api/v1/grants", post(grant))
        .route("/api/v1/projects", post(create_project).get(list_projects))
        .route(
            "/api/v1/projects/{id}",
            get(get_project).patch(patch_project).delete(delete_project),
        )
        .route("/api/v1/projects/{id}/labels", patch(patch_labels))
        .route(
            "/api/v1/projects/{id}/limits",
            get(get_limits).put(put_limits).patch(patch_project),
        )
        .route("/api/v1/projects/{id}/state", get(get_state).put(put_state))
        .route(
            "/api/v1/projects/{id}/settings",
            get(get_settings).patch(patch_settings),
        )
        .route("/api/v1/projects/{id}/look-tokens", post(mint_look_token))
        .route("/api/v1/projects/{id}/tree", get(tree))
        .route("/api/v1/projects/{id}/files/{*path}", get(read_file))
        .route("/api/v1/projects/{id}/search", get(search))
        .route("/api/v1/projects/{id}/history", get(history))
        .route("/api/v1/projects/{id}/commits", post(commit))
        .route("/api/v1/projects/{id}/commits/{sha}", get(commit_detail))
        .route("/api/v1/projects/{id}/diff", get(diff))
        .route("/api/v1/projects/{id}/archives", post(archive))
        .route("/api/v1/projects/{id}/promote", post(promote))
        .route("/api/v1/projects/{id}/rollback", post(rollback))
        .route("/api/v1/projects/{id}/drafts/{draft}", delete(delete_draft))
        .route(
            "/api/v1/projects/{id}/deployments",
            get(list_deployments).post(trigger_deploy),
        )
        .route(
            "/api/v1/projects/{id}/deployments/{dep}",
            get(get_deployment),
        )
        .route(
            "/api/v1/projects/{id}/deployments/{dep}/log",
            get(deployment_log),
        )
        .route("/api/v1/projects/{id}/targets", get(targets))
        .route("/api/v1/projects/{id}/previews", post(preview_create))
        .route(
            "/api/v1/projects/{id}/previews/{target}",
            delete(preview_delete),
        )
        .route("/api/v1/projects/{id}/builds", post(build_create))
        .route("/api/v1/projects/{id}/builds/{build}", get(build_get))
        .route("/api/v1/projects/{id}/builds/{build}/log", get(build_log))
        .route("/api/v1/projects/{id}/env", get(list_env).post(set_env))
        .route("/api/v1/projects/{id}/env/{name}", delete(delete_env))
        .route(
            "/api/v1/projects/{id}/domains",
            get(list_domains).post(add_domain),
        )
        .route("/api/v1/projects/{id}/domains/verify", post(verify_domain))
        .route(
            "/api/v1/projects/{id}/domains/{host}",
            delete(remove_domain),
        )
        .route(
            "/api/v1/projects/{id}/transfer/import",
            post(not_found_json),
        )
        .route("/api/v1/projects/{id}/logs/entries", get(log_entries))
        .route(
            "/api/v1/projects/{id}/metrics/summary",
            get(metrics_summary),
        )
        .route(
            "/api/v1/projects/{id}/errors",
            get(errors_overview).patch(errors_triage),
        )
        .route("/api/v1/projects/{id}/errors/{fp}", get(error_detail))
        .route("/api/v1/projects/{id}/data/d1", get(d1_databases))
        .route("/api/v1/projects/{id}/data/d1/{db}/tables", get(d1_tables))
        .route(
            "/api/v1/projects/{id}/data/d1/{db}/tables/{table}/schema",
            get(d1_schema),
        )
        .route(
            "/api/v1/projects/{id}/data/d1/{db}/tables/{table}/rows",
            post(d1_rows),
        )
        .route("/api/v1/projects/{id}/data/d1/{db}/write", post(d1_write))
        .route(
            "/api/v1/projects/{id}/data/d1/{db}/delete-rows",
            post(d1_delete_rows),
        )
        .route("/api/v1/projects/{id}/data/d1/{db}/query", post(d1_query))
        .route(
            "/api/v1/projects/{id}/data/d1/{db}/snapshots",
            get(snapshot_list).post(snapshot_create),
        )
        .route(
            "/api/v1/projects/{id}/data/d1/{db}/snapshots/{snap}",
            get(snapshot_download).delete(snapshot_delete),
        )
        .route(
            "/api/v1/projects/{id}/data/d1/{db}/snapshots/{snap}/restore",
            post(snapshot_restore),
        )
        .route("/api/v1/projects/{id}/data/r2", get(r2_buckets))
        .route("/api/v1/projects/{id}/data/r2/{bucket}", get(r2_list))
        .route(
            "/api/v1/projects/{id}/data/r2/{bucket}/object",
            get(r2_file).put(r2_upload),
        )
        .route(
            "/api/v1/projects/{id}/data/r2/{bucket}/object/raw",
            get(r2_raw),
        )
        .route(
            "/api/v1/projects/{id}/data/r2/{bucket}/delete",
            post(r2_delete),
        )
        .route("/api/v1/projects/{id}/data/do", get(do_classes))
        .route("/api/v1/projects/{id}/data/do/{class}", get(do_instances))
        .route("/api/v1/usage", get(usage_page))
        .route("/stub-archive/{id}/{sha}", get(archive_bytes))
        .route("/stub-object/{snap}", get(object_bytes))
        .fallback(not_found_json)
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024))
        .with_state(state)
}

/// Spawn the stub on a loopback port and return its base URL.
pub(crate) async fn spawn() -> NoiteStub {
    let state = Arc::new(StubState::default());
    let app = router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the noite stub");
    let addr = listener.local_addr().expect("stub addr");
    let base = format!("http://{addr}");
    register(&base, &state);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    NoiteStub { base, state }
}

/// Spawn the stub from synchronous code (test-state constructors).
/// Inside a runtime (the usual test case) the server runs as a task on
/// it and dies with the test; outside one it gets a leaked
/// current-thread runtime thread.
pub(crate) fn spawn_sync() -> NoiteStub {
    let state = Arc::new(StubState::default());
    let app = router(state.clone());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the noite stub");
    listener
        .set_nonblocking(true)
        .expect("stub listener nonblocking");
    let addr = listener.local_addr().expect("stub addr");
    let base = format!("http://{addr}");
    register(&base, &state);
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn(async move {
                let listener = tokio::net::TcpListener::from_std(listener).expect("stub listener");
                let _ = axum::serve(listener, app).await;
            });
        }
        Err(_) => {
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("stub runtime");
                rt.block_on(async move {
                    let listener =
                        tokio::net::TcpListener::from_std(listener).expect("stub listener");
                    let _ = axum::serve(listener, app).await;
                });
            });
        }
    }
    NoiteStub { base, state }
}

async fn not_found_json() -> axum::response::Response {
    not_found("stub: no such route")
}

async fn grant(State(state): State<Arc<StubState>>, Json(body): Json<Value>) -> impl IntoResponse {
    let project_id = body
        .get("projectId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let scopes: Vec<String> = body
        .get("scopes")
        .and_then(Value::as_array)
        .map(|scopes| {
            scopes
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let bearer = format!(
        "stub-bearer-{}",
        state.next_grant.fetch_add(1, Ordering::SeqCst) + 1
    );
    state.grants.lock().await.push(MintedGrant {
        bearer: bearer.clone(),
        project_id,
        scopes,
    });
    Json(json!({
        "bearer": bearer,
        "grantId": "g-1",
        "expiresAt": "2030-01-01T00:00:00Z"
    }))
}

// ---------------------------------------------------------------------------
// Projects
// ---------------------------------------------------------------------------

fn project_json(p: &Project) -> Value {
    json!({
        "id": p.id,
        "slug": p.slug,
        "labels": p.labels,
        "servingSha": p.serving_sha,
    })
}

async fn create_project(
    State(state): State<Arc<StubState>>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    if state.pause_next_project.swap(false, Ordering::SeqCst) {
        state.project_reached.notify_one();
        state.project_release.notified().await;
    }
    state.projects_created.fetch_add(1, Ordering::SeqCst);
    let slug = body
        .get("slug")
        .and_then(Value::as_str)
        .unwrap_or("hosted")
        .to_string();
    let labels: HashMap<String, String> = body
        .get("labels")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let key = body
        .get("idempotencyKey")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut inner = state.inner.lock().await;
    if let Some(key) = &key {
        if let Some(id) = inner.idem_projects.get(key).cloned() {
            // Replay (possibly resurrecting a deleted project under the
            // same id, which the retry-after-failure path relies on).
            let project = inner.project_or_create(&id);
            if project.slug == id {
                project.slug = slug.clone();
            }
            for (k, v) in &labels {
                project.labels.entry(k.clone()).or_insert_with(|| v.clone());
            }
            let out = project_json(project);
            return (StatusCode::CREATED, Json(out)).into_response();
        }
    }
    inner.next_project += 1;
    let id = format!("h-{}", inner.next_project);
    if let Some(key) = &key {
        inner.idem_projects.insert(key.clone(), id.clone());
    }
    let project = Project::new(id.clone(), slug, labels);
    let out = project_json(&project);
    inner.projects.insert(id, project);
    (StatusCode::CREATED, Json(out)).into_response()
}

async fn list_projects(
    State(state): State<Arc<StubState>>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let label = query.get("label").cloned().unwrap_or_default();
    let (lk, lv) = label.split_once('=').unwrap_or((&label, ""));
    let inner = state.inner.lock().await;
    let projects: Vec<Value> = inner
        .projects
        .values()
        .filter(|p| label.is_empty() || p.labels.get(lk).is_some_and(|v| v == lv))
        .map(project_json)
        .collect();
    Json(json!({"projects": projects})).into_response()
}

async fn get_project(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let inner = state.inner.lock().await;
    match inner.projects.get(&id) {
        Some(p) => Json(project_json(p)).into_response(),
        None => not_found("stub: no such project"),
    }
}

async fn patch_labels(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    if let Some(set) = body.get("set").and_then(Value::as_object) {
        for (k, v) in set {
            if let Some(s) = v.as_str() {
                project.labels.insert(k.clone(), s.to_string());
            }
        }
    }
    Json(json!({})).into_response()
}

async fn patch_project(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    // The limits PATCH fallback and plain project patches: merge labels if
    // present, otherwise accept and echo nothing.
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    if let Some(set) = body.get("set").and_then(Value::as_object) {
        for (k, v) in set {
            if let Some(s) = v.as_str() {
                project.labels.insert(k.clone(), s.to_string());
            }
        }
    }
    Json(json!({})).into_response()
}

async fn delete_project(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    if inner.projects.remove(&id).is_some() {
        drop(inner);
        state.deleted.lock().await.push(id);
        StatusCode::NO_CONTENT.into_response()
    } else {
        not_found("stub: no such project")
    }
}

// ---------------------------------------------------------------------------
// Settings cluster: limits / state / settings / env / domains / look-tokens
// ---------------------------------------------------------------------------

async fn get_limits(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    Json(inner.project_or_create(&id).limits.clone()).into_response()
}

async fn put_limits(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    project.limits = body.clone();
    Json(body).into_response()
}

fn state_json(p: &Project) -> Value {
    json!({"projectId": p.id, "state": p.state, "updatedAt": now_iso(), "updatedBy": "stub"})
}

async fn get_state(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    Json(state_json(inner.project_or_create(&id))).into_response()
}

async fn put_state(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let new_state = body
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("active")
        .to_string();
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    project.state = new_state;
    Json(state_json(project)).into_response()
}

async fn get_settings(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let on = inner.project_or_create(&id).browser_telemetry;
    Json(json!({"browserTelemetry": on})).into_response()
}

async fn patch_settings(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    if let Some(on) = body.get("browserTelemetry").and_then(Value::as_bool) {
        project.browser_telemetry = on;
    }
    Json(json!({"browserTelemetry": project.browser_telemetry})).into_response()
}

async fn mint_look_token(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: String,
) -> axum::response::Response {
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    state.look_mints.lock().await.push((id.clone(), auth, body));
    {
        let mut inner = state.inner.lock().await;
        inner.project_or_create(&id);
    }
    Json(json!({
        "projectId": id,
        "token": "stub-look-token",
        "expiresAt": "2030-01-01T00:00:00Z"
    }))
    .into_response()
}

fn env_json(e: &EnvRec) -> Value {
    json!({"name": e.name, "secret": e.secret, "updatedAt": e.updated_at})
}

async fn list_env(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let mut env = project.env.clone();
    env.sort_by(|a, b| a.name.cmp(&b.name));
    let rows: Vec<Value> = env.iter().map(env_json).collect();
    Json(rows).into_response()
}

async fn set_env(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let value = body
        .get("value")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let secret = body.get("secret").and_then(Value::as_bool).unwrap_or(false);
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let rec = EnvRec {
        name: name.clone(),
        value,
        secret,
        updated_at: now_iso(),
    };
    if let Some(existing) = project.env.iter_mut().find(|e| e.name == name) {
        *existing = rec;
    } else {
        project.env.push(rec);
    }
    let row = project.env.iter().find(|e| e.name == name).unwrap();
    Json(env_json(row)).into_response()
}

async fn delete_env(
    State(state): State<Arc<StubState>>,
    Path((id, name)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    inner.project_or_create(&id).env.retain(|e| e.name != name);
    Json(json!({})).into_response()
}

fn domain_json(d: &DomainRec) -> Value {
    json!({
        "hostname": d.hostname,
        "status": d.status,
        "verifiedAt": d.verified_at,
        "verificationToken": d.token,
    })
}

async fn list_domains(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let rows: Vec<Value> = inner
        .project_or_create(&id)
        .domains
        .iter()
        .map(domain_json)
        .collect();
    Json(rows).into_response()
}

async fn add_domain(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let hostname = body
        .get("hostname")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    if !project.domains.iter().any(|d| d.hostname == hostname) {
        project.domains.push(DomainRec {
            hostname: hostname.clone(),
            status: "pending".to_string(),
            verified_at: None,
            token: format!("stub-txt-{hostname}"),
        });
    }
    let rows: Vec<Value> = project.domains.iter().map(domain_json).collect();
    Json(rows).into_response()
}

async fn verify_domain(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let hostname = body
        .get("hostname")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    if let Some(d) = project.domains.iter_mut().find(|d| d.hostname == hostname) {
        d.status = "verified".to_string();
        d.verified_at = Some(now_iso());
    }
    let rows: Vec<Value> = project.domains.iter().map(domain_json).collect();
    Json(rows).into_response()
}

async fn remove_domain(
    State(state): State<Arc<StubState>>,
    Path((id, host)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    project.domains.retain(|d| d.hostname != host);
    let rows: Vec<Value> = project.domains.iter().map(domain_json).collect();
    Json(rows).into_response()
}

// ---------------------------------------------------------------------------
// Git reads
// ---------------------------------------------------------------------------

/// Noite's tree line-count text cap and aggregate byte budget.
const MAX_TREE_BLOB: usize = 256 * 1024;
const MAX_LINES_BYTES: u64 = 16 * 1024 * 1024;

/// Noite's byte line count: split at `\n`, with a final unterminated line
/// still counted (empty content is 0).
fn count_lines(content: &[u8]) -> u64 {
    let newlines = content.iter().filter(|byte| **byte == b'\n').count() as u64;
    newlines + u64::from(!content.is_empty() && !content.ends_with(b"\n"))
}

async fn tree(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let rev = query.get("ref").map(String::as_str);
    let prefix = query.get("prefix").cloned();
    let with_lines = query.get("lines").is_some_and(|value| value == "true");
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let sha = project.resolve(rev.or(Some("main"))).filter(|_s| {
        // `ref` absent means head; an unborn repo 404s so materialize
        // reads an empty base.
        rev.is_some() || project.main_tip.is_some()
    });
    let Some(sha) = sha else {
        return not_found(
            &rev.map(|r| format!("unknown commit {r:?}"))
                .unwrap_or_else(|| "stub: unborn".to_string()),
        );
    };
    let Some(commit) = project.commits.get(&sha) else {
        return not_found("stub: unborn");
    };
    let mut spent = 0u64;
    let files: Vec<Value> = commit
        .tree
        .iter()
        .filter(|(path, _)| match &prefix {
            None => true,
            Some(p) => {
                let p = p.strip_suffix('/').unwrap_or(p);
                path.as_str() == p || path.starts_with(&format!("{p}/"))
            }
        })
        .map(|(path, bytes)| {
            let mut lines = Value::Null;
            if with_lines && bytes.len() <= MAX_TREE_BLOB {
                let size = bytes.len() as u64;
                if spent.saturating_add(size) <= MAX_LINES_BYTES {
                    spent += size;
                    if !bytes.contains(&0) {
                        lines = json!(count_lines(bytes));
                    }
                }
            }
            json!({
                "path": path,
                "size": bytes.len(),
                "sha": blob_id(bytes),
                "mode": "100644",
                "lines": lines,
            })
        })
        .collect();
    Json(json!({"sha": sha, "files": files, "truncated": false})).into_response()
}

async fn read_file(
    State(state): State<Arc<StubState>>,
    Path((id, path)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let rev = query.get("ref").map(String::as_str);
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let Some(sha) = project.resolve(rev.or(Some("main"))) else {
        return not_found(
            &rev.map(|r| format!("unknown commit {r:?}"))
                .unwrap_or_else(|| "stub: unborn".to_string()),
        );
    };
    let Some(commit) = project.commits.get(&sha) else {
        return not_found("stub: unborn");
    };
    let Some(bytes) = commit.tree.get(&path) else {
        return not_found(&format!("not found: {path}"));
    };
    let binary = is_binary(bytes);
    const READ_CAP: usize = 256 * 1024;
    let truncated = bytes.len() > READ_CAP;
    let visible = if truncated {
        &bytes[..READ_CAP]
    } else {
        bytes.as_slice()
    };
    let text = if binary {
        String::new()
    } else {
        String::from_utf8_lossy(visible).into_owned()
    };
    Json(json!({
        "sha": sha,
        "blob": blob_id(bytes),
        "size": bytes.len(),
        "truncated": truncated,
        "binary": binary,
        "text": text,
    }))
    .into_response()
}

fn stub_is_generated(path: &str) -> bool {
    if path
        .split('/')
        .any(|seg| seg == "node_modules" || seg == "dist")
    {
        return true;
    }
    let base = path.rsplit('/').next().unwrap_or(path);
    matches!(
        base,
        "package-lock.json"
            | "bun.lock"
            | "bun.lockb"
            | "yarn.lock"
            | "pnpm-lock.yaml"
            | "Cargo.lock"
            | "Gemfile.lock"
            | "poetry.lock"
            | "composer.lock"
            | "Pipfile.lock"
    )
}

fn glob_match(pattern: &str, path: &str) -> bool {
    // Minimal glob: `**` any run, `*` non-separator run, `?` one char.
    let mut re = String::from("^");
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' => {
                if chars.peek() == Some(&'*') {
                    chars.next();
                    re.push_str(".*");
                } else {
                    re.push_str("[^/]*");
                }
            }
            '?' => re.push_str("[^/]"),
            '.' | '+' | '(' | ')' | '|' | '^' | '$' | '{' | '}' | '[' | ']' | '\\' => {
                re.push('\\');
                re.push(c);
            }
            _ => re.push(c),
        }
    }
    re.push('$');
    regex::Regex::new(&re).is_ok_and(|r| r.is_match(path))
}

async fn search(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    uri: axum::http::Uri,
) -> axum::response::Response {
    let query_text = query.get("query").cloned().unwrap_or_default();
    let rev = query.get("ref").cloned();
    let is_regex = query.get("regex").is_some_and(|v| v == "true");
    let case_insensitive = query.get("caseInsensitive").is_some_and(|v| v == "true");
    let word = query.get("word").is_some_and(|v| v == "true");
    let context: usize = query
        .get("context")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let limit: usize = query
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(200);
    // Repeated `paths=` keys: a HashMap keeps only the last, so collect
    // every value from the raw query string.
    let paths: Vec<String> = uri
        .query()
        .unwrap_or_default()
        .split('&')
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            (k == "paths").then(|| {
                percent_encoding::percent_decode_str(v)
                    .decode_utf8_lossy()
                    .into_owned()
            })
        })
        .collect();
    if paths.iter().any(|g| g.split('/').any(|seg| seg == "..")) {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_glob",
            "invalid glob: path globs must not contain `..`",
        );
    }
    let regex = if is_regex {
        let pattern = if word {
            format!(r"\b(?:{query_text})\b")
        } else {
            query_text.clone()
        };
        regex::RegexBuilder::new(&pattern)
            .case_insensitive(case_insensitive)
            .build()
            .ok()
    } else {
        None
    };
    if is_regex && regex.is_none() {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_regex",
            "stub: invalid regex",
        );
    }
    let matches_line = |line: &str| -> bool {
        if let Some(re) = &regex {
            re.is_match(line)
        } else if word {
            let hay = if case_insensitive {
                line.to_lowercase()
            } else {
                line.to_string()
            };
            let needle = if case_insensitive {
                query_text.to_lowercase()
            } else {
                query_text.clone()
            };
            let mut found = false;
            let mut start = 0;
            while let Some(pos) = hay[start..].find(&needle) {
                let at = start + pos;
                let before_ok = at == 0
                    || !hay.as_bytes()[at - 1].is_ascii_alphanumeric()
                        && hay.as_bytes()[at - 1] != b'_';
                let after = at + needle.len();
                let after_ok = after >= hay.len()
                    || !hay.as_bytes()[after].is_ascii_alphanumeric()
                        && hay.as_bytes()[after] != b'_';
                if before_ok && after_ok {
                    found = true;
                    break;
                }
                start = at + 1;
            }
            found
        } else if case_insensitive {
            line.to_lowercase().contains(&query_text.to_lowercase())
        } else {
            line.contains(&query_text)
        }
    };
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let sha = project
        .resolve(rev.as_deref().or(Some("main")))
        .unwrap_or_default();
    let mut hits: Vec<Value> = Vec::new();
    let mut truncated = false;
    if let Some(commit) = project.commits.get(&sha) {
        let mut hit_count = 0usize;
        let include_generated = query.get("includeGenerated").is_some_and(|v| v == "true");
        for (path, bytes) in &commit.tree {
            if !include_generated && stub_is_generated(path) {
                continue;
            }
            if !paths.is_empty()
                && !paths.iter().any(|g| {
                    glob_match(g, path)
                        || (!g.contains('/')
                            && glob_match(g, path.rsplit('/').next().unwrap_or(path)))
                })
            {
                continue;
            }
            let Ok(text) = std::str::from_utf8(bytes) else {
                continue;
            };
            if is_binary(bytes) {
                continue;
            }
            let lines: Vec<&str> = text.lines().collect();
            let match_lines: Vec<usize> = lines
                .iter()
                .enumerate()
                .filter(|(_, l)| matches_line(l))
                .map(|(i, _)| i)
                .collect();
            for &idx in &match_lines {
                if hit_count >= limit {
                    truncated = true;
                    break;
                }
                hit_count += 1;
                hits.push(
                    json!({"path": path, "line": idx + 1, "text": lines[idx], "context": false}),
                );
                if context > 0 {
                    for ci in idx.saturating_sub(context)
                        ..=(idx + context).min(lines.len().saturating_sub(1))
                    {
                        if ci == idx {
                            continue;
                        }
                        if ci < lines.len() {
                            hits.push(json!({"path": path, "line": ci + 1, "text": lines[ci], "context": true}));
                        }
                    }
                }
            }
            if truncated {
                break;
            }
        }
        // Context entries were appended per-match; the client folds by
        // line proximity, order among context lines does not matter.
    }
    Json(json!({
        "ref": rev.clone().unwrap_or_else(|| "HEAD".to_string()),
        "sha": sha,
        "matches": hits,
        "truncated": truncated,
    }))
    .into_response()
}

/// The stored message after its first blank line, matching Noite's
/// `subject` + `%b` summary split.
fn stored_body(message: &str) -> String {
    match message.split_once("\n\n") {
        Some((_, rest)) => rest.trim_start_matches('\n').to_string(),
        None => String::new(),
    }
}

fn summary_json(c: &CommitRec) -> Value {
    json!({
        "sha": c.sha,
        "parents": c.parents,
        "authorName": c.author_name,
        "authorEmail": c.author_email,
        "authoredAt": c.authored_at,
        "subject": c.message.lines().next().unwrap_or(""),
        "body": stored_body(&c.message),
    })
}

async fn history(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let rev = query.get("ref").map(String::as_str);
    let at_path = query.get("path").cloned();
    let skip: usize = query.get("skip").and_then(|v| v.parse().ok()).unwrap_or(0);
    let limit: usize = query
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let Some(tip) = project.resolve(rev.or(Some("main"))) else {
        return Json(json!({"commits": [], "nextSkip": null})).into_response();
    };
    // First-parent chain from the tip.
    let mut chain: Vec<String> = Vec::new();
    let mut cur = Some(tip);
    while let Some(sha) = cur {
        let Some(commit) = project.commits.get(&sha) else {
            break;
        };
        if let Some(p) = &at_path {
            let parent_tree: Option<&BTreeMap<String, Vec<u8>>> = commit
                .parents
                .first()
                .and_then(|par| project.commits.get(par))
                .map(|c| &c.tree);
            let before = parent_tree.and_then(|t| t.get(p));
            let after = commit.tree.get(p);
            if before == after {
                cur = commit.parents.first().cloned();
                continue;
            }
        }
        chain.push(sha.clone());
        cur = commit.parents.first().cloned();
    }
    let page: Vec<Value> = chain
        .iter()
        .skip(skip)
        .take(limit)
        .filter_map(|sha| project.commits.get(sha))
        .map(summary_json)
        .collect();
    let taken = page.len();
    let next_skip = if skip + taken < chain.len() {
        json!(skip + taken)
    } else {
        Value::Null
    };
    Json(json!({"commits": page, "nextSkip": next_skip})).into_response()
}

async fn commit_detail(
    State(state): State<Arc<StubState>>,
    Path((id, sha)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let Some(commit) = project
        .commits
        .get(&sha)
        .or_else(|| {
            project
                .resolve(Some(&sha))
                .and_then(|s| project.commits.get(&s))
        })
        .cloned()
    else {
        return not_found(&format!("unknown commit {sha:?}"));
    };
    let empty = BTreeMap::new();
    let parent_tree = commit
        .parents
        .first()
        .and_then(|p| project.commits.get(p))
        .map(|c| &c.tree)
        .unwrap_or(&empty);
    let (files, patch) = tree_diff(parent_tree, &commit.tree);
    let body = stored_body(&commit.message);
    Json(json!({
        "commit": summary_json(&commit),
        "body": body,
        "files": files,
        "patch": patch,
        "truncated": false,
    }))
    .into_response()
}

async fn diff(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let base = query.get("base").cloned().unwrap_or_default();
    let head = query.get("head").cloned().unwrap_or_default();
    let mode = query.get("mode").map(String::as_str).unwrap_or("three-dot");
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let (Some(base_sha), Some(head_sha)) =
        (project.resolve(Some(&base)), project.resolve(Some(&head)))
    else {
        return not_found(&format!("unknown commit {base:?}..{head:?}"));
    };
    // Three-dot diffs from the merge base to head; two-dot diffs the two
    // trees literally (`git diff base head`), reversed ranges included.
    let diff_base_sha = match mode {
        "three-dot" => project.merge_base(&base_sha, &head_sha),
        "two-dot" => Some(base_sha.clone()),
        other => {
            return err(
                StatusCode::BAD_REQUEST,
                "invalid_argument",
                &format!("unknown diff mode {other:?}"),
            )
        }
    };
    let empty = BTreeMap::new();
    let base_tree = diff_base_sha
        .as_ref()
        .and_then(|sha| project.commits.get(sha))
        .map(|c| c.tree.clone())
        .unwrap_or_else(|| empty.clone());
    let head_tree = project
        .commits
        .get(&head_sha)
        .map(|c| &c.tree)
        .unwrap_or(&empty);
    let (files, patch) = tree_diff(&base_tree, head_tree);
    Json(json!({
        "baseSha": base_sha,
        "headSha": head_sha,
        "files": files,
        "patch": patch,
        "truncated": false,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Commits, promote, rollback, archives
// ---------------------------------------------------------------------------

async fn commit(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    if state.fail_commits.load(Ordering::SeqCst) {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "stub: commit failed",
        );
    }
    let idem_key = body
        .get("idempotencyKey")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut inner = state.inner.lock().await;
    let at = inner.tick();
    let project = inner.project_or_create(&id);
    if let Some(key) = &idem_key {
        if let Some(sha) = project.idem_commits.get(key) {
            let sha = sha.clone();
            return (StatusCode::CREATED, Json(json!({"sha": sha}))).into_response();
        }
    }
    let message = body
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let author_name = body
        .pointer("/author/name")
        .and_then(Value::as_str)
        .unwrap_or("Outer")
        .to_string();
    let author_email = body
        .pointer("/author/email")
        .and_then(Value::as_str)
        .unwrap_or("outer@invalid")
        .to_string();
    let parent = body
        .get("parent")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mode_draft = body
        .get("draft")
        .and_then(Value::as_str)
        .map(str::to_string);
    let copy_from = body
        .get("copyTreeFrom")
        .and_then(Value::as_str)
        .map(str::to_string);

    let (tree, parents): (BTreeMap<String, Vec<u8>>, Vec<String>) = if let Some(src) = &copy_from {
        let Some(src_sha) = project.resolve(Some(src)) else {
            return not_found("stub: copyTreeFrom not found");
        };
        if let Some(p) = &parent {
            if project.main_tip.as_deref() != Some(p.as_str()) {
                return conflict("tip_moved", "stub: tip moved");
            }
        }
        let tree = project
            .commits
            .get(&src_sha)
            .map(|c| c.tree.clone())
            .unwrap_or_default();
        let parents = match &parent {
            Some(p) => vec![p.clone()],
            None => project.main_tip.clone().into_iter().collect(),
        };
        (tree, parents)
    } else if let Some(draft) = &mode_draft {
        let existing = project.drafts.get(draft).cloned();
        // CAS against the draft tip only when the draft already exists;
        // for a fresh draft id `parent` is the content parent (the ship
        // rebase rebuild passes the moved main tip).
        if let Some(p) = &parent {
            if existing.is_some() && existing.as_deref() != Some(p.as_str()) {
                return conflict("tip_moved", "stub: draft tip moved");
            }
        }
        let base_sha = parent
            .clone()
            .or(existing.clone())
            .or_else(|| project.main_tip.clone());
        let mut tree = base_sha
            .as_ref()
            .and_then(|s| project.commits.get(s))
            .map(|c| c.tree.clone())
            .unwrap_or_default();
        // Per-file pins are enforced against the commit's parent on every
        // commit: Noite checks them server-side before anything lands.
        if let Some(resp) = apply_changes(&body, &mut tree) {
            return resp;
        }
        let parents = base_sha.into_iter().collect();
        (tree, parents)
    } else {
        if let Some(p) = &parent {
            if project.main_tip.as_deref() != Some(p.as_str()) {
                return conflict("tip_moved", "stub: tip moved");
            }
        }
        let base_sha = parent.clone().or_else(|| project.main_tip.clone());
        let mut tree = base_sha
            .as_ref()
            .and_then(|s| project.commits.get(s))
            .map(|c| c.tree.clone())
            .unwrap_or_default();
        if let Some(resp) = apply_changes(&body, &mut tree) {
            return resp;
        }
        let parents = base_sha.into_iter().collect();
        (tree, parents)
    };

    let sha = commit_id(&tree, &parents, &author_name, &author_email, at, &message);
    let rec = CommitRec {
        sha: sha.clone(),
        parents,
        author_name,
        author_email,
        authored_at: at,
        message,
        tree,
    };
    project.commits.insert(sha.clone(), rec);
    if let Some(draft) = &mode_draft {
        project.drafts.insert(draft.clone(), sha.clone());
    } else {
        project.main_tip = Some(sha.clone());
        project.queue_production(&sha);
    }
    if let Some(key) = &idem_key {
        project.idem_commits.insert(key.clone(), sha.clone());
    }
    state.commits.fetch_add(1, Ordering::SeqCst);
    (StatusCode::CREATED, Json(json!({"sha": sha}))).into_response()
}

/// Noite's commit caps, mirrored so the stub refuses what Noite refuses.
const STUB_MAX_WRITES_EDITS: usize = 100;
const STUB_MAX_TEXT_BYTES: usize = 256 * 1024;
const STUB_MAX_COMMIT_BYTES: usize = 25 * 1024 * 1024;
const STUB_MAX_PATCH_BYTES: usize = 1024 * 1024;

fn bad_request(message: String) -> axum::response::Response {
    err(StatusCode::BAD_REQUEST, "invalid_argument", &message)
}

fn stub_path(path: &str) -> Option<axum::response::Response> {
    if path.is_empty()
        || path.len() > 512
        || path.starts_with('/')
        || path.contains('\\')
        || path.chars().any(|c| c.is_control())
    {
        return Some(bad_request(format!("bad path {path}")));
    }
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." || comp == ".git" {
            return Some(bad_request(format!("bad path {path}")));
        }
    }
    None
}

/// Shape validation mirroring Noite's: single-file rules, line bounds and
/// move shape, in Noite's order. Content checks (pins, matches, ranges
/// against the tree, hunks) run after.
#[allow(clippy::too_many_arguments)]
fn check_stub_shapes(
    puts: &[Value],
    edits: &[Value],
    line_edits: &[Value],
    inserts: &[Value],
    patch: Option<&str>,
    deletes: &[String],
    renames: &[(String, String)],
) -> Option<axum::response::Response> {
    let write_paths: Vec<&str> = puts
        .iter()
        .filter_map(|p| p.get("path").and_then(Value::as_str))
        .collect();
    for path in deletes.iter().map(String::as_str) {
        if let Some(resp) = stub_path(path) {
            return Some(resp);
        }
        if write_paths.contains(&path)
            || edits
                .iter()
                .any(|e| e.get("path").and_then(Value::as_str) == Some(path))
            || line_edits
                .iter()
                .any(|e| e.get("path").and_then(Value::as_str) == Some(path))
            || inserts
                .iter()
                .any(|i| i.get("path").and_then(Value::as_str) == Some(path))
        {
            return Some(bad_request(format!(
                "{path} is both written and deleted in one commit — a draft ships as one commit, so the rule spans every stage call: keep the write or the delete, not both; ship/discard the draft and start over"
            )));
        }
    }
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for path in &write_paths {
        if let Some(resp) = stub_path(path) {
            return Some(resp);
        }
        if !seen.insert(path) {
            return Some(bad_request(format!(
                "{path} is written more than once in one commit — a draft ships as one commit, so the rule spans every stage call: put the final content in one write, or ship/discard the draft and start over"
            )));
        }
    }
    let edited = |path: &str| {
        edits
            .iter()
            .any(|e| e.get("path").and_then(Value::as_str) == Some(path))
            || line_edits
                .iter()
                .any(|e| e.get("path").and_then(Value::as_str) == Some(path))
            || inserts
                .iter()
                .any(|i| i.get("path").and_then(Value::as_str) == Some(path))
    };
    for path in &write_paths {
        if edited(path) {
            return Some(bad_request(format!(
                "{path} is both written and edited in one commit — a draft ships as one commit, so the rule spans every stage call: keep the write or the edit, not both; put the final content in one write, or ship/discard the draft and start over"
            )));
        }
    }
    for e in edits.iter().chain(line_edits.iter()).chain(inserts.iter()) {
        let path = e.get("path").and_then(Value::as_str).unwrap_or("");
        if let Some(resp) = stub_path(path) {
            return Some(resp);
        }
    }
    for e in edits {
        let path = e.get("path").and_then(Value::as_str).unwrap_or("");
        let old = e.get("old").and_then(Value::as_str).unwrap_or("");
        if old.is_empty() {
            return Some(bad_request(format!(
                "invalid edit in {path}: `old` must not be empty"
            )));
        }
    }
    for e in line_edits {
        let path = e.get("path").and_then(Value::as_str).unwrap_or("");
        let start = e.get("startLine").and_then(Value::as_u64).unwrap_or(0);
        let end = e.get("endLine").and_then(Value::as_u64).unwrap_or(0);
        if start < 1 {
            return Some(bad_request(format!(
                "invalid edit in {path}: start_line is 1-based"
            )));
        }
        if end < start {
            return Some(bad_request(format!(
                "invalid edit in {path}: end_line must not precede start_line"
            )));
        }
    }
    for e in edits {
        let path = e.get("path").and_then(Value::as_str).unwrap_or("");
        if line_edits
            .iter()
            .any(|l| l.get("path").and_then(Value::as_str) == Some(path))
            || inserts
                .iter()
                .any(|i| i.get("path").and_then(Value::as_str) == Some(path))
        {
            return Some(bad_request(format!(
                "{path} mixes exact edits with line edits or inserts in one commit; send them as separate commits"
            )));
        }
    }
    // Overlapping ranges and inserts landing inside a replaced range.
    {
        use std::collections::HashMap;
        let mut ranges: HashMap<&str, Vec<(u64, u64)>> = HashMap::new();
        for e in line_edits {
            let path = e.get("path").and_then(Value::as_str).unwrap_or("");
            let start = e.get("startLine").and_then(Value::as_u64).unwrap_or(0);
            let end = e.get("endLine").and_then(Value::as_u64).unwrap_or(0);
            ranges.entry(path).or_default().push((start, end));
        }
        for (path, mut spans) in ranges {
            spans.sort();
            for w in spans.windows(2) {
                if w[0].1 >= w[1].0 {
                    return Some(bad_request(format!(
                        "overlapping line edits in {path}: ranges must not overlap, and inserts must not land inside a replaced range"
                    )));
                }
            }
        }
        for i in inserts {
            let path = i.get("path").and_then(Value::as_str).unwrap_or("");
            let at = i.get("afterLine").and_then(Value::as_u64).unwrap_or(0);
            if line_edits.iter().any(|e| {
                e.get("path").and_then(Value::as_str) == Some(path)
                    && e.get("startLine").and_then(Value::as_u64).unwrap_or(1) <= at
                    && at < e.get("endLine").and_then(Value::as_u64).unwrap_or(0)
            }) {
                return Some(bad_request(format!(
                    "overlapping line edits in {path}: ranges must not overlap, and inserts must not land inside a replaced range"
                )));
            }
        }
    }
    let _ = patch;
    // Move shape: Noite's rules (a `to` that is written or deleted still
    // lands — the tree build applies moves first — but a clobbered or
    // replaced edit target never can).
    {
        use std::collections::HashSet;
        let mut froms = HashSet::new();
        let mut tos = HashSet::new();
        for (from, to) in renames {
            if let Some(resp) = stub_path(from).or_else(|| stub_path(to)) {
                return Some(resp);
            }
            if from == to {
                return Some(bad_request(format!("invalid move: {from} targets itself")));
            }
            if !froms.insert(from.as_str()) {
                return Some(bad_request(format!("invalid move: {from} is moved twice")));
            }
            if !tos.insert(to.as_str()) {
                return Some(bad_request(format!("invalid move: {to} is a target twice")));
            }
            if deletes.contains(from) {
                return Some(bad_request(format!("invalid move: {from} is also deleted")));
            }
            if write_paths.contains(&from.as_str()) || edited(from) {
                return Some(bad_request(format!("invalid move: {from} is also written")));
            }
            if edited(to) {
                return Some(bad_request(format!("invalid move: {to} is also edited")));
            }
        }
    }
    None
}

fn not_found_path(path: &str) -> axum::response::Response {
    err(
        StatusCode::NOT_FOUND,
        "not_found",
        &format!("{path} not found"),
    )
}

enum StubReadError {
    NotFound(String),
    Bad(String),
}

impl StubReadError {
    fn into_response(self) -> axum::response::Response {
        match self {
            StubReadError::NotFound(path) => not_found_path(&path),
            StubReadError::Bad(message) => bad_request(message),
        }
    }
}

fn stub_text(tree: &BTreeMap<String, Vec<u8>>, path: &str) -> Result<String, StubReadError> {
    let Some(bytes) = tree.get(path) else {
        return Err(StubReadError::NotFound(path.to_string()));
    };
    if bytes.len() > STUB_MAX_TEXT_BYTES {
        return Err(StubReadError::Bad(format!(
            "{path} exceeds {STUB_MAX_TEXT_BYTES} bytes"
        )));
    }
    String::from_utf8(bytes.clone())
        .map_err(|_| StubReadError::Bad(format!("invalid edit in {path}: file is not UTF-8 text")))
}

struct StubClosest {
    start: u64,
    end: u64,
    text: String,
    whitespace_only: bool,
}

struct StubEditFailure {
    index: usize,
    path: String,
    matches: usize,
    closest: Option<StubClosest>,
}

fn stub_push(
    path: &str,
    content: String,
    staged: &mut BTreeMap<String, Vec<u8>>,
    total: &mut usize,
) -> Option<axum::response::Response> {
    if content.len() > STUB_MAX_TEXT_BYTES {
        return Some(bad_request(format!(
            "{path} exceeds {STUB_MAX_TEXT_BYTES} bytes"
        )));
    }
    if content.as_bytes().contains(&0) {
        return Some(bad_request(format!(
            "{path} looks binary (NUL byte in text)"
        )));
    }
    *total = total.saturating_add(content.len());
    if *total > STUB_MAX_COMMIT_BYTES {
        return Some(bad_request("commit exceeds 25 MB of files".to_string()));
    }
    staged.insert(path.to_string(), content.into_bytes());
    None
}

/// Exact-match edits against the parent tree, in request order, collecting
/// every failure (a failed edit leaves its file's text unchanged for the
/// edits after it). The zero-match hint quotes the closest window exactly
/// like Noite's.
fn apply_stub_edits(
    edits: &[Value],
    tree: &BTreeMap<String, Vec<u8>>,
    staged: &mut BTreeMap<String, Vec<u8>>,
    total: &mut usize,
) -> Option<axum::response::Response> {
    if edits.is_empty() {
        return None;
    }
    let mut failures: Vec<StubEditFailure> = Vec::new();
    let mut texts: Vec<(String, String)> = Vec::new();
    for (index, e) in edits.iter().enumerate() {
        let path = e
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let old = e
            .get("old")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let new = e
            .get("new")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let replace_all = e
            .get("replaceAll")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let slot = match texts.iter().position(|(p, _)| *p == path) {
            Some(slot) => slot,
            None => match stub_text(tree, &path) {
                Ok(content) => {
                    texts.push((path.clone(), content));
                    texts.len() - 1
                }
                Err(err) => return Some(err.into_response()),
            },
        };
        let content = &texts[slot].1;
        let count = content.matches(old.as_str()).count();
        if count == 0 || (!replace_all && count > 1) {
            let closest = if count == 0 {
                stub_closest(content, &old)
            } else {
                None
            };
            failures.push(StubEditFailure {
                index,
                path,
                matches: count,
                closest,
            });
            continue;
        }
        let next = if replace_all {
            content.replace(old.as_str(), new.as_str())
        } else {
            content.replacen(old.as_str(), new.as_str(), 1)
        };
        texts[slot].1 = next;
    }
    if !failures.is_empty() {
        // Same join as Noite (and the local engine's display): failures
        // join with `"; "` after a leading space each.
        let mut out = String::from("exact edits do not match:");
        for (i, failure) in failures.iter().enumerate() {
            if i > 0 {
                out.push_str("; ");
            }
            out.push(' ');
            if failure.matches == 0 {
                out.push_str(&format!(
                    "edit {} in {:?} matched 0 times (need exactly 1, or set replace_all)",
                    failure.index, failure.path,
                ));
                if let Some(closest) = &failure.closest {
                    out.push_str(&format!(
                        "; closest lines {}-{}:\n{}",
                        closest.start, closest.end, closest.text,
                    ));
                    if closest.whitespace_only {
                        out.push_str(&format!(
                            "\ndiffers only in whitespace; use line_edits lines {}-{} instead",
                            closest.start, closest.end,
                        ));
                    } else {
                        out.push_str(&format!(
                            "\nadjust `old` to match that text, or use line_edits lines {}-{}",
                            closest.start, closest.end,
                        ));
                    }
                }
            } else {
                out.push_str(&format!(
                    "edit {} in {:?} matched {} times (need exactly 1, or set replace_all)",
                    failure.index, failure.path, failure.matches,
                ));
            }
        }
        return Some(bad_request(out));
    }
    for (path, text) in texts {
        if let Some(resp) = stub_push(&path, text, staged, total) {
            return Some(resp);
        }
    }
    None
}

fn stub_squish(line: &str) -> String {
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The file window best matching `old`, like Noite's closest-region hint.
fn stub_closest(content: &str, old: &str) -> Option<StubClosest> {
    let old_lines: Vec<&str> = old.lines().collect();
    if old_lines.is_empty() {
        return None;
    }
    let file_lines: Vec<&str> = content.lines().collect();
    if file_lines.is_empty() {
        return None;
    }
    let old_norm: Vec<String> = old_lines.iter().map(|l| stub_squish(l)).collect();
    let file_norm: Vec<String> = file_lines.iter().map(|l| stub_squish(l)).collect();
    let width = old_norm.len().min(file_norm.len());
    let mut need: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for line in &old_norm {
        *need.entry(line.as_str()).or_default() += 1;
    }
    let overlap = |have: &std::collections::HashMap<&str, usize>| -> usize {
        need.iter()
            .map(|(line, n)| (*n).min(have.get(line).copied().unwrap_or(0)))
            .sum()
    };
    let mut have: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for line in &file_norm[..width] {
        *have.entry(line.as_str()).or_default() += 1;
    }
    let mut best = 0usize;
    let mut best_score = overlap(&have);
    for start in 1..=(file_norm.len() - width) {
        let out = file_norm[start - 1].as_str();
        if let Some(left) = have.get_mut(out) {
            *left -= 1;
            if *left == 0 {
                have.remove(out);
            }
        }
        let pushed = file_norm[start + width - 1].as_str();
        *have.entry(pushed).or_default() += 1;
        let score = overlap(&have);
        if score > best_score {
            best_score = score;
            best = start;
        }
    }
    let end = best + width;
    let shown = end.min(best + 15);
    let text: Vec<String> = file_lines[best..shown]
        .iter()
        .enumerate()
        .map(|(i, line)| format!("{}│ {line}", best + i + 1))
        .collect();
    let whitespace_only = width == old_norm.len()
        && file_norm[best..end] == old_norm[..]
        && file_lines[best..end] != old_lines[..];
    Some(StubClosest {
        start: (best + 1) as u64,
        end: shown as u64,
        text: text.join("\n"),
        whitespace_only,
    })
}

/// Line replaces and inserts in one ascending pass over the original
/// numbering, preserving the trailing-newline state.
#[allow(clippy::too_many_lines)]
fn apply_stub_line_ops(
    line_edits: &[Value],
    inserts: &[Value],
    tree: &BTreeMap<String, Vec<u8>>,
    staged: &mut BTreeMap<String, Vec<u8>>,
    total: &mut usize,
) -> Option<axum::response::Response> {
    if line_edits.is_empty() && inserts.is_empty() {
        return None;
    }
    fn op_path(e: &Value) -> &str {
        e.get("path").and_then(Value::as_str).unwrap_or("")
    }
    let mut order: Vec<&str> = Vec::new();
    let mut grouped: std::collections::HashMap<&str, (Vec<&Value>, Vec<&Value>)> =
        std::collections::HashMap::new();
    for e in line_edits {
        grouped
            .entry(op_path(e))
            .or_insert_with(|| {
                order.push(op_path(e));
                (Vec::new(), Vec::new())
            })
            .0
            .push(e);
    }
    for i in inserts {
        grouped
            .entry(op_path(i))
            .or_insert_with(|| {
                order.push(op_path(i));
                (Vec::new(), Vec::new())
            })
            .1
            .push(i);
    }
    for path in order {
        let (replaces, insertions) = &grouped[path];
        let base_text = match stub_text(tree, path) {
            Ok(text) => text,
            Err(err) => return Some(err.into_response()),
        };
        let lines: Vec<&str> = base_text.lines().collect();
        let n = lines.len() as u64;
        let base_trailing = base_text.ends_with('\n');
        let mut reps: Vec<&Value> = replaces.to_vec();
        reps.sort_by_key(|e| e.get("startLine").and_then(Value::as_u64).unwrap_or(0));
        for e in &reps {
            let (start, end) = (
                e.get("startLine").and_then(Value::as_u64).unwrap_or(0),
                e.get("endLine").and_then(Value::as_u64).unwrap_or(0),
            );
            if end > n {
                return Some(bad_request(format!(
                    "line range {start}-{end} in {path} is out of range (the file has {n} lines)"
                )));
            }
        }
        for i in insertions.iter() {
            let at = i.get("afterLine").and_then(Value::as_u64).unwrap_or(0);
            if at > n {
                return Some(bad_request(format!(
                    "insert after line {at} in {path} is out of range (the file has {n} lines)"
                )));
            }
        }
        let mut out: Vec<String> = Vec::new();
        for i in insertions
            .iter()
            .filter(|i| i.get("afterLine").and_then(Value::as_u64).unwrap_or(0) == 0)
        {
            out.extend(
                i.get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .lines()
                    .map(str::to_string),
            );
        }
        let mut ri = 0usize;
        let mut line = 1u64;
        while line <= n {
            let cur_start = reps
                .get(ri)
                .and_then(|e| e.get("startLine").and_then(Value::as_u64));
            if cur_start == Some(line) {
                let e = reps[ri];
                let end = e.get("endLine").and_then(Value::as_u64).unwrap_or(0);
                out.extend(
                    e.get("new")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .lines()
                        .map(str::to_string),
                );
                for i in insertions
                    .iter()
                    .filter(|i| i.get("afterLine").and_then(Value::as_u64).unwrap_or(0) == end)
                {
                    out.extend(
                        i.get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .lines()
                            .map(str::to_string),
                    );
                }
                line = end + 1;
                ri += 1;
                continue;
            }
            out.push(lines[(line - 1) as usize].to_string());
            for i in insertions
                .iter()
                .filter(|i| i.get("afterLine").and_then(Value::as_u64).unwrap_or(0) == line)
            {
                out.extend(
                    i.get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .lines()
                        .map(str::to_string),
                );
            }
            line += 1;
        }
        let trailing = if out.is_empty() {
            false
        } else if n == 0 {
            insertions
                .iter()
                .rev()
                .find(|i| i.get("afterLine").and_then(Value::as_u64).unwrap_or(0) == 0)
                .is_some_and(|last| {
                    last.get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .ends_with('\n')
                })
        } else {
            base_trailing
        };
        let mut content = out.join("\n");
        if trailing {
            content.push('\n');
        }
        if let Some(resp) = stub_push(path, content, staged, total) {
            return Some(resp);
        }
    }
    None
}

fn blob_conflict(path: &str, expected: &str, current: &str) -> axum::response::Response {
    conflict(
        "blob_conflict",
        &format!("blob conflict in {path}: expected {expected}, current {current}"),
    )
}

#[derive(Debug, Clone)]
enum StubHunkLine {
    Context(String),
    Remove(String),
    Add(String),
    NoNewline,
}

#[derive(Debug, Clone)]
struct StubHunk {
    old_start: Option<u64>,
    old_count: u64,
    new_count: u64,
    numbered: bool,
    lines: Vec<StubHunkLine>,
}

#[derive(Debug, Clone)]
struct StubPatchFile {
    old_path: Option<String>,
    new_path: Option<String>,
    rename_from: Option<String>,
    rename_to: Option<String>,
    hunks: Vec<StubHunk>,
}

/// Push the open Codex hunk, inferring its line counts for a bare `@@`.
fn flush_stub_hunk(cur_hunk: &mut Option<StubHunk>, cur_hunks: &mut Vec<StubHunk>) {
    if let Some(mut h) = cur_hunk.take() {
        if !h.numbered {
            let (mut old_count, mut new_count) = (0u64, 0u64);
            for line in &h.lines {
                match line {
                    StubHunkLine::Context(_) => {
                        old_count += 1;
                        new_count += 1;
                    }
                    StubHunkLine::Remove(_) => old_count += 1,
                    StubHunkLine::Add(_) => new_count += 1,
                    StubHunkLine::NoNewline => {}
                }
            }
            h.old_count = old_count;
            h.new_count = new_count;
        }
        cur_hunks.push(h);
    }
}

/// Push the open Codex file (an add, or an update possibly renamed by a
/// following `*** Move to:`).
#[allow(clippy::too_many_arguments)]
fn flush_stub_file(
    cur_path: &mut Option<String>,
    cur_add: &mut bool,
    cur_hunk: &mut Option<StubHunk>,
    cur_hunks: &mut Vec<StubHunk>,
    rename_to: &mut Option<String>,
    out: &mut Vec<StubPatchFile>,
) {
    if let Some(mut h) = cur_hunk.take() {
        if !h.numbered {
            let (mut old_count, mut new_count) = (0u64, 0u64);
            for line in &h.lines {
                match line {
                    StubHunkLine::Context(_) => {
                        old_count += 1;
                        new_count += 1;
                    }
                    StubHunkLine::Remove(_) => old_count += 1,
                    StubHunkLine::Add(_) => new_count += 1,
                    StubHunkLine::NoNewline => {}
                }
            }
            h.old_count = old_count;
            h.new_count = new_count;
        }
        cur_hunks.push(h);
    }
    if let Some(path) = cur_path.take() {
        let hunks = std::mem::take(cur_hunks);
        if *cur_add {
            out.push(StubPatchFile {
                old_path: None,
                new_path: Some(path),
                rename_from: None,
                rename_to: rename_to.take(),
                hunks,
            });
        } else {
            out.push(StubPatchFile {
                old_path: Some(path.clone()),
                new_path: Some(path),
                rename_from: None,
                rename_to: rename_to.take(),
                hunks,
            });
        }
        *cur_add = false;
    } else {
        rename_to.take();
    }
}

#[derive(Debug, Clone)]
enum StubPatchKind {
    Add(String),
    Delete(String),
    Modify(String),
    Rename { from: String, to: String },
}

/// Parse a unified diff or Codex `*** Begin Patch` block, resolve each
/// file's kind, and validate targets — mirroring Noite's messages.
fn stub_parse_patch(patch: &str) -> Result<Vec<(StubPatchKind, Vec<StubHunk>)>, String> {
    let parsed = if patch.trim_start().starts_with("*** Begin Patch") {
        stub_parse_codex(patch)?
    } else {
        stub_parse_unified(patch)?
    };
    if parsed.is_empty() {
        return Err("bad patch: patch touches no files".to_string());
    }
    if parsed.len() > STUB_MAX_WRITES_EDITS {
        return Err(format!(
            "commit exceeds {STUB_MAX_WRITES_EDITS} combined writes, edits, line edits and inserts (got {})",
            parsed.len()
        ));
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(parsed.len());
    for f in &parsed {
        let kind = match (&f.rename_from, &f.rename_to) {
            (Some(from), Some(to)) => {
                if from == to {
                    return Err(format!("invalid move: {from} targets itself"));
                }
                StubPatchKind::Rename {
                    from: from.clone(),
                    to: to.clone(),
                }
            }
            (Some(_), None) | (None, Some(_)) => {
                return Err(
                    "bad patch: rename needs both `rename from` and `rename to`".to_string()
                );
            }
            (None, None) => match (&f.old_path, &f.new_path) {
                (None, Some(new)) => StubPatchKind::Add(new.clone()),
                (Some(old), None) => StubPatchKind::Delete(old.clone()),
                (Some(old), Some(new)) if old == new => StubPatchKind::Modify(new.clone()),
                (Some(old), Some(new)) => {
                    return Err(format!(
                        "bad patch: patch renames {old} to {new} without `rename from`/`rename to` headers"
                    ));
                }
                (None, None) => return Err("bad patch: patch file block has no paths".to_string()),
            },
        };
        let target = match &kind {
            StubPatchKind::Add(p) | StubPatchKind::Delete(p) | StubPatchKind::Modify(p) => {
                p.clone()
            }
            StubPatchKind::Rename { to, .. } => to.clone(),
        };
        if stub_path(&target).is_some() {
            return Err(format!("bad path {target:?}: rejected before use"));
        }
        if !seen.insert(target.clone()) {
            return Err(format!("bad patch: patch touches {target} twice"));
        }
        out.push((kind, f.hunks.clone()));
    }
    Ok(out)
}

fn stub_clean_path(raw: &str) -> String {
    let cut = raw.split('\t').next().unwrap_or("").trim_end();
    if cut.len() >= 2 && cut.starts_with('"') && cut.ends_with('"') {
        cut[1..cut.len() - 1].to_string()
    } else {
        cut.to_string()
    }
}

fn stub_strip_prefix(path: &str, prefix: char) -> String {
    let mut chars = path.chars();
    if chars.next() == Some(prefix) && chars.next() == Some('/') {
        path[2..].to_string()
    } else {
        path.to_string()
    }
}

fn stub_parse_unified(patch: &str) -> Result<Vec<StubPatchFile>, String> {
    let bad = |msg: String| msg;
    let lines: Vec<&str> = patch
        .lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let mut i = 0;
    while i < lines.len() && lines[i].trim().is_empty() {
        i += 1;
    }
    let mut out = Vec::new();
    let mut rename_from: Option<String> = None;
    let mut rename_to: Option<String> = None;
    while i < lines.len() {
        let line = lines[i];
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        if line.starts_with("diff --git ") {
            rename_from = None;
            rename_to = None;
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("rename from ") {
            rename_from = Some(stub_clean_path(rest));
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("rename to ") {
            rename_to = Some(stub_clean_path(rest));
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("Binary files ") {
            let who = rest.strip_suffix(" differ").unwrap_or(rest);
            return Err(bad(format!(
                "binary patches are refused ({who}); use full-file writes with base64"
            )));
        }
        if line.starts_with("old mode")
            || line.starts_with("new mode")
            || line.starts_with("new file")
            || line.starts_with("deleted file")
            || line.starts_with("index ")
            || line.starts_with("similarity ")
            || line.starts_with("dissimilarity ")
        {
            i += 1;
            continue;
        }
        if line.starts_with("--- ")
            && lines
                .get(i + 1)
                .is_some_and(|next| next.starts_with("+++ "))
        {
            let old_raw = stub_clean_path(&line[4..]);
            let new_raw = stub_clean_path(&lines[i + 1][4..]);
            i += 2;
            let old_path = if old_raw == "/dev/null" {
                None
            } else {
                Some(stub_strip_prefix(&old_raw, 'a'))
            };
            let new_path = if new_raw == "/dev/null" {
                None
            } else {
                Some(stub_strip_prefix(&new_raw, 'b'))
            };
            let label = old_path
                .as_deref()
                .or(new_path.as_deref())
                .unwrap_or("patch")
                .to_string();
            let mut hunks = Vec::new();
            while i < lines.len() && lines[i].starts_with("@@") {
                let (hunk, next) = stub_parse_numbered_hunk(&lines, i, &label)?;
                hunks.push(hunk);
                i = next;
            }
            out.push(StubPatchFile {
                old_path,
                new_path,
                rename_from: rename_from.take(),
                rename_to: rename_to.take(),
                hunks,
            });
            continue;
        }
        return Err(bad(format!("bad patch: unexpected line {line:?}")));
    }
    Ok(out)
}

fn stub_parse_numbered_hunk(
    lines: &[&str],
    i: usize,
    label: &str,
) -> Result<(StubHunk, usize), String> {
    let bad = |msg: String| format!("bad patch: {msg}");
    let header = lines[i];
    let after_first = header
        .strip_prefix("@@")
        .ok_or_else(|| bad(format!("bad hunk header in {label}: {header:?}")))?;
    let end = after_first
        .find("@@")
        .ok_or_else(|| bad(format!("bad hunk header in {label}: {header:?}")))?;
    let (old_start, old_count, _, new_count) =
        stub_parse_hunk_ranges(after_first[..end].trim(), label)?;
    let mut j = i + 1;
    let mut body = Vec::new();
    while j < lines.len() {
        let l = lines[j];
        if l.starts_with("@@") || l.starts_with("diff --git ") {
            break;
        }
        if l.starts_with("--- ")
            && lines
                .get(j + 1)
                .is_some_and(|next| next.starts_with("+++ "))
        {
            break;
        }
        if let Some(text) = l.strip_prefix('+') {
            body.push(StubHunkLine::Add(text.to_string()));
        } else if let Some(text) = l.strip_prefix('-') {
            body.push(StubHunkLine::Remove(text.to_string()));
        } else if let Some(text) = l.strip_prefix(' ') {
            body.push(StubHunkLine::Context(text.to_string()));
        } else if l == "\\ No newline at end of file" {
            body.push(StubHunkLine::NoNewline);
        } else if l.is_empty() {
            body.push(StubHunkLine::Context(String::new()));
        } else {
            return Err(bad(format!("bad patch line in {label}: {l:?}")));
        }
        j += 1;
    }
    Ok((
        StubHunk {
            old_start: Some(old_start),
            old_count,
            new_count,
            numbered: true,
            lines: body,
        },
        j,
    ))
}

fn stub_parse_hunk_ranges(s: &str, label: &str) -> Result<(u64, u64, u64, u64), String> {
    let bad = |msg: String| format!("bad patch: {msg}");
    let mut parts = s.split_whitespace();
    let old = parts
        .next()
        .ok_or_else(|| bad(format!("bad hunk header in {label}: {s:?}")))?;
    let new = parts
        .next()
        .ok_or_else(|| bad(format!("bad hunk header in {label}: {s:?}")))?;
    if parts.next().is_some() {
        return Err(bad(format!("bad hunk header in {label}: {s:?}")));
    }
    let (old_start, old_count) = stub_parse_hunk_range(old, '-', label)?;
    let (new_start, new_count) = stub_parse_hunk_range(new, '+', label)?;
    Ok((old_start, old_count, new_start, new_count))
}

fn stub_parse_hunk_range(s: &str, sign: char, label: &str) -> Result<(u64, u64), String> {
    let bad = |msg: String| format!("bad patch: {msg}");
    let body = s
        .strip_prefix(sign)
        .ok_or_else(|| bad(format!("bad hunk header in {label}: {s:?}")))?;
    match body.split_once(',') {
        Some((start, count)) => {
            let start: u64 = start
                .parse()
                .map_err(|_| bad(format!("bad hunk header in {label}: {s:?}")))?;
            let count: u64 = count
                .parse()
                .map_err(|_| bad(format!("bad hunk header in {label}: {s:?}")))?;
            Ok((start, count))
        }
        None => {
            let start: u64 = body
                .parse()
                .map_err(|_| bad(format!("bad hunk header in {label}: {s:?}")))?;
            Ok((start, 1))
        }
    }
}

fn stub_parse_codex(patch: &str) -> Result<Vec<StubPatchFile>, String> {
    let bad = |msg: String| format!("bad patch: {msg}");
    let mut out = Vec::new();
    let mut cur_path: Option<String> = None;
    let mut cur_add = false;
    let mut cur_hunks: Vec<StubHunk> = Vec::new();
    let mut cur_hunk: Option<StubHunk> = None;
    let mut rename_to: Option<String> = None;
    let mut begun = false;
    let mut done = false;
    for raw in patch.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if !begun {
            if line.trim().is_empty() {
                continue;
            }
            if line == "*** Begin Patch" {
                begun = true;
                continue;
            }
            return Err(bad(format!("bad patch: unexpected line {line:?}")));
        }
        if line == "*** End Patch" {
            flush_stub_file(
                &mut cur_path,
                &mut cur_add,
                &mut cur_hunk,
                &mut cur_hunks,
                &mut rename_to,
                &mut out,
            );
            done = true;
            break;
        }
        if line == "*** Begin Patch" {
            return Err(bad("bad patch: nested `*** Begin Patch`".to_string()));
        }
        if let Some(path) = line.strip_prefix("*** Update File: ") {
            flush_stub_file(
                &mut cur_path,
                &mut cur_add,
                &mut cur_hunk,
                &mut cur_hunks,
                &mut rename_to,
                &mut out,
            );
            cur_path = Some(path.trim().to_string());
            continue;
        }
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            flush_stub_file(
                &mut cur_path,
                &mut cur_add,
                &mut cur_hunk,
                &mut cur_hunks,
                &mut rename_to,
                &mut out,
            );
            cur_path = Some(path.trim().to_string());
            cur_add = true;
            cur_hunk = Some(StubHunk {
                old_start: Some(0),
                old_count: 0,
                new_count: 0,
                numbered: false,
                lines: Vec::new(),
            });
            continue;
        }
        if let Some(path) = line.strip_prefix("*** Delete File: ") {
            flush_stub_file(
                &mut cur_path,
                &mut cur_add,
                &mut cur_hunk,
                &mut cur_hunks,
                &mut rename_to,
                &mut out,
            );
            out.push(StubPatchFile {
                old_path: Some(path.trim().to_string()),
                new_path: None,
                rename_from: None,
                rename_to: None,
                hunks: Vec::new(),
            });
            continue;
        }
        if let Some(path) = line.strip_prefix("*** Move to: ") {
            let to = path.trim().to_string();
            if to.is_empty() {
                return Err(bad("bad patch: empty `*** Move to:`".to_string()));
            }
            if cur_path.is_none() {
                return Err(bad("bad patch: `*** Move to:` without a file".to_string()));
            }
            if rename_to.replace(to).is_some() {
                return Err(bad("bad patch: two `*** Move to:` for one file".to_string()));
            }
            continue;
        }
        if line.starts_with("*** ") {
            return Err(bad(format!("bad patch: unexpected line {line:?}")));
        }
        if let Some(inner) = line.strip_prefix("@@") {
            if cur_path.is_none() {
                return Err(bad(format!("bad patch: hunk outside a file: {line:?}")));
            }
            if cur_add {
                return Err(bad(
                    "bad patch: hunks are refused in `*** Add File:`".to_string()
                ));
            }
            flush_stub_hunk(&mut cur_hunk, &mut cur_hunks);
            let end = inner.find("@@");
            let numbered =
                end.is_some_and(|e| stub_parse_hunk_ranges(inner[..e].trim(), "__codex__").is_ok());
            if numbered {
                let end = end.unwrap_or(0);
                let (old_start, old_count, _, new_count) =
                    stub_parse_hunk_ranges(inner[..end].trim(), "__codex__")
                        .map_err(|e| format!("bad patch: {e}"))?;
                cur_hunk = Some(StubHunk {
                    old_start: Some(old_start),
                    old_count,
                    new_count,
                    numbered: true,
                    lines: Vec::new(),
                });
            } else {
                cur_hunk = Some(StubHunk {
                    old_start: None,
                    old_count: 0,
                    new_count: 0,
                    numbered: false,
                    lines: Vec::new(),
                });
            }
            continue;
        }
        if line.trim().is_empty() {
            flush_stub_hunk(&mut cur_hunk, &mut cur_hunks);
            continue;
        }
        if line == "\\ No newline at end of file" {
            match cur_hunk.as_mut() {
                Some(h) => h.lines.push(StubHunkLine::NoNewline),
                None => return Err(bad("bad patch: content outside a hunk".to_string())),
            }
            continue;
        }
        if cur_add {
            match cur_hunk.as_mut() {
                Some(h) => {
                    if let Some(text) = line.strip_prefix('+') {
                        h.lines.push(StubHunkLine::Add(text.to_string()));
                    } else {
                        return Err(bad(format!("bad patch line: {line:?}")));
                    }
                }
                None => return Err(bad("bad patch: content outside a file".to_string())),
            }
            continue;
        }
        if let Some(h) = cur_hunk.as_mut() {
            if let Some(text) = line.strip_prefix('+') {
                h.lines.push(StubHunkLine::Add(text.to_string()));
            } else if let Some(text) = line.strip_prefix('-') {
                h.lines.push(StubHunkLine::Remove(text.to_string()));
            } else if let Some(text) = line.strip_prefix(' ') {
                h.lines.push(StubHunkLine::Context(text.to_string()));
            } else {
                return Err(bad(format!("bad patch line: {line:?}")));
            }
            continue;
        }
        return Err(bad("bad patch: content outside a hunk".to_string()));
    }
    if !done {
        return Err(bad("bad patch: missing `*** End Patch`".to_string()));
    }
    Ok(out)
}

fn stub_apply_hunks(
    old_lines: &[String],
    old_trailing: bool,
    hunks: &[StubHunk],
    file: &str,
) -> Result<(Vec<String>, bool), String> {
    for (hi, h) in hunks.iter().enumerate() {
        for (li, line) in h.lines.iter().enumerate() {
            if matches!(line, StubHunkLine::NoNewline) {
                match li.checked_sub(1).and_then(|p| h.lines.get(p)) {
                    Some(StubHunkLine::Context(_) | StubHunkLine::Remove(_) | StubHunkLine::Add(_)) => {}
                    _ => return Err(format!("bad patch: stray `\\ No newline at end of file` marker in hunk {} of {file}", hi + 1)),
                }
            }
        }
    }
    let mut last_emit: Option<(usize, usize)> = None;
    for (hi, h) in hunks.iter().enumerate() {
        for (li, line) in h.lines.iter().enumerate() {
            if matches!(line, StubHunkLine::Context(_) | StubHunkLine::Add(_)) {
                last_emit = Some((hi, li));
            }
        }
    }
    for (hi, h) in hunks.iter().enumerate() {
        for (li, line) in h.lines.iter().enumerate() {
            if matches!(line, StubHunkLine::NoNewline) {
                let prev = li.checked_sub(1).and_then(|p| h.lines.get(p));
                if matches!(prev, Some(StubHunkLine::Add(_) | StubHunkLine::Context(_)))
                    && last_emit != Some((hi, li - 1))
                {
                    return Err(format!("bad patch: stray `\\ No newline at end of file` marker in hunk {} of {file}", hi + 1));
                }
            }
        }
    }
    let marked_final = last_emit.is_some_and(|(hi, li)| {
        matches!(hunks[hi].lines.get(li + 1), Some(StubHunkLine::NoNewline))
    });
    let mut new_lines: Vec<String> = Vec::new();
    let mut cursor = 0usize;
    let mut touches_eof = false;
    for (hi, h) in hunks.iter().enumerate() {
        let hunk_no = hi + 1;
        let reject =
            |reason: &str| format!("patch hunk {hunk_no} in {file} does not apply: {reason}");
        let start = match h.old_start {
            Some(s) => {
                if s == 0 {
                    if h.old_count != 0 {
                        return Err(reject("old start 0 with a nonempty old range"));
                    }
                    if cursor != 0 {
                        return Err(reject("hunk overlaps an earlier hunk"));
                    }
                    0
                } else {
                    // `s` is 1-based and unbounded: a past-EOF start is a
                    // typed refusal, never a wrap or a panicking slice.
                    let start = (s - 1) as usize;
                    if start > old_lines.len() {
                        return Err(reject("hunk starts past the end of the file"));
                    }
                    start
                }
            }
            None => stub_locate_hunk(old_lines, h).map_err(|reason| reject(&reason))?,
        };
        if start < cursor {
            return Err(reject("hunk overlaps an earlier hunk"));
        }
        let (mut want_old, mut want_new) = (0u64, 0u64);
        for line in &h.lines {
            match line {
                StubHunkLine::Context(_) => {
                    want_old += 1;
                    want_new += 1;
                }
                StubHunkLine::Remove(_) => want_old += 1,
                StubHunkLine::Add(_) => want_new += 1,
                StubHunkLine::NoNewline => {}
            }
        }
        if h.numbered && (want_old != h.old_count || want_new != h.new_count) {
            return Err(format!("bad patch: hunk {hunk_no} of {file} holds {want_old}/{want_new} old/new lines, header says {}/{}", h.old_count, h.new_count));
        }
        let want_old_lines: usize =
            usize::try_from(want_old).map_err(|_| reject("hunk runs past the end of the file"))?;
        let end = start
            .checked_add(want_old_lines)
            .filter(|end| *end <= old_lines.len())
            .ok_or_else(|| reject("hunk runs past the end of the file"))?;
        if start == old_lines.len() || (want_old_lines > 0 && end == old_lines.len()) {
            touches_eof = true;
        }
        new_lines.extend(old_lines[cursor..start].iter().cloned());
        cursor = start;
        for line in &h.lines {
            match line {
                StubHunkLine::Context(t) => {
                    if old_lines.get(cursor) != Some(t) {
                        return Err(reject(&format!("context mismatch at line {}", cursor + 1)));
                    }
                    new_lines.push(t.clone());
                    cursor += 1;
                }
                StubHunkLine::Remove(t) => {
                    if old_lines.get(cursor) != Some(t) {
                        return Err(reject(&format!("removal mismatch at line {}", cursor + 1)));
                    }
                    cursor += 1;
                }
                StubHunkLine::Add(t) => new_lines.push(t.clone()),
                StubHunkLine::NoNewline => {}
            }
        }
    }
    new_lines.extend(old_lines[cursor..].iter().cloned());
    let trailing = if new_lines.is_empty() || marked_final {
        false
    } else if touches_eof {
        true
    } else {
        old_trailing
    };
    Ok((new_lines, trailing))
}

fn stub_locate_hunk(old_lines: &[String], hunk: &StubHunk) -> Result<usize, String> {
    let seq: Vec<&str> = hunk
        .lines
        .iter()
        .filter_map(|line| match line {
            StubHunkLine::Context(t) | StubHunkLine::Remove(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    if seq.is_empty() {
        return Err("hunk has no context to locate it".to_string());
    }
    let mut found = Vec::new();
    if seq.len() <= old_lines.len() {
        for w in 0..=old_lines.len() - seq.len() {
            if old_lines[w..w + seq.len()]
                .iter()
                .map(String::as_str)
                .eq(seq.iter().copied())
            {
                found.push(w);
            }
        }
    }
    match found.as_slice() {
        [one] => Ok(*one),
        [] => Err("context matches nowhere in the file".to_string()),
        _ => Err(format!(
            "context matches {} places; use numbered hunks",
            found.len()
        )),
    }
}

/// Apply one patch against the parent tree, atomically: results accumulate
/// locally and land only on full success.
fn apply_stub_patch(
    patch: &str,
    tree: &mut BTreeMap<String, Vec<u8>>,
    staged: &mut BTreeMap<String, Vec<u8>>,
    total: &mut usize,
) -> Option<axum::response::Response> {
    let parsed = match stub_parse_patch(patch) {
        Ok(parsed) => parsed,
        Err(message) => return Some(bad_request(message)),
    };
    let mut new_files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut new_deletes: Vec<String> = Vec::new();
    let mut new_moves: Vec<(String, String)> = Vec::new();
    for (kind, hunks) in &parsed {
        match kind {
            StubPatchKind::Add(path) => {
                if tree.contains_key(path) {
                    return Some(bad_request(format!(
                        "bad patch: {path} already exists; a patch can only add new files"
                    )));
                }
                match stub_apply_hunks(&[], false, hunks, path) {
                    Ok((lines, trailing)) => {
                        let mut content = lines.join("\n");
                        if trailing {
                            content.push('\n');
                        }
                        if let Some(resp) = stub_push(path, content, &mut new_files, total) {
                            return Some(resp);
                        }
                    }
                    Err(message) => return Some(bad_request(message)),
                }
            }
            StubPatchKind::Delete(path) => {
                if !tree.contains_key(path) {
                    return Some(not_found_path(path));
                }
                if !hunks.is_empty() {
                    let text = match stub_text(tree, path) {
                        Ok(text) => text,
                        Err(err) => return Some(err.into_response()),
                    };
                    let old: Vec<String> = text.lines().map(str::to_string).collect();
                    match stub_apply_hunks(&old, text.ends_with('\n'), hunks, path) {
                        Ok((lines, _)) => {
                            if !lines.is_empty() {
                                return Some(bad_request(format!(
                                    "patch hunk {} in {path} does not apply: delete hunk leaves lines behind",
                                    hunks.len()
                                )));
                            }
                        }
                        Err(message) => return Some(bad_request(message)),
                    }
                }
                new_deletes.push(path.clone());
            }
            StubPatchKind::Modify(path) => {
                let text = match stub_text(tree, path) {
                    Ok(text) => text,
                    Err(err) => return Some(err.into_response()),
                };
                let old: Vec<String> = text.lines().map(str::to_string).collect();
                match stub_apply_hunks(&old, text.ends_with('\n'), hunks, path) {
                    Ok((lines, trailing)) => {
                        let mut content = lines.join("\n");
                        if trailing {
                            content.push('\n');
                        }
                        if let Some(resp) = stub_push(path, content, &mut new_files, total) {
                            return Some(resp);
                        }
                    }
                    Err(message) => return Some(bad_request(message)),
                }
            }
            StubPatchKind::Rename { from, to } => {
                if !tree.contains_key(from) {
                    return Some(not_found_path(from));
                }
                if tree.contains_key(to) {
                    return Some(bad_request(format!("bad patch: {to} already exists")));
                }
                if hunks.is_empty() {
                    new_moves.push((from.clone(), to.clone()));
                } else {
                    let text = match stub_text(tree, from) {
                        Ok(text) => text,
                        Err(err) => return Some(err.into_response()),
                    };
                    let old: Vec<String> = text.lines().map(str::to_string).collect();
                    match stub_apply_hunks(&old, text.ends_with('\n'), hunks, to) {
                        Ok((lines, trailing)) => {
                            let mut content = lines.join("\n");
                            if trailing {
                                content.push('\n');
                            }
                            if content.len() > STUB_MAX_TEXT_BYTES {
                                return Some(bad_request(format!(
                                    "{to} exceeds {STUB_MAX_TEXT_BYTES} bytes"
                                )));
                            }
                            if content.as_bytes().contains(&0) {
                                return Some(bad_request(format!(
                                    "{to} looks binary (NUL byte in text)"
                                )));
                            }
                            *total = total.saturating_add(content.len());
                            if *total > STUB_MAX_COMMIT_BYTES {
                                return Some(bad_request(
                                    "commit exceeds 25 MB of files".to_string(),
                                ));
                            }
                            new_moves.push((from.clone(), to.clone()));
                            new_files.insert(to.clone(), content.into_bytes());
                        }
                        Err(message) => return Some(bad_request(message)),
                    }
                }
            }
        }
    }
    // Renames re-point the base blob; the source leaves the tree. (A
    // hunk-carrying rename's `to` content arrived in `new_files` above.)
    let mut new_froms = Vec::new();
    for (from, to) in new_moves {
        if hunks_for(&parsed, from.as_str(), to.as_str()) {
            // content already staged
        } else if let Some(bytes) = tree.get(&from).cloned() {
            staged.insert(to, bytes);
        }
        new_froms.push(from);
    }
    for (path, bytes) in new_files {
        staged.insert(path, bytes);
    }
    for from in new_froms {
        tree.remove(&from);
        staged.remove(&from);
    }
    for path in new_deletes {
        tree.remove(&path);
        staged.remove(&path);
    }
    None
}

/// Whether the parsed patch carries hunks for the `from → to` rename
/// (its `to` content was computed, not re-pointed).
fn hunks_for(parsed: &[(StubPatchKind, Vec<StubHunk>)], from: &str, to: &str) -> bool {
    parsed.iter().any(|(kind, hunks)| {
        matches!(kind, StubPatchKind::Rename { from: f, to: t } if f == from && t == to)
            && !hunks.is_empty()
    })
}

/// Apply the commits body to `tree`: puts, deletes, renames, and the edit
/// ops (exact edits, line edits, inserts, one patch) with per-file pins.
/// `Some(response)` carries Noite's coded refusal. The message formats
/// match Noite's so the client's error mapping parses them back.
#[allow(clippy::too_many_lines)]
fn apply_changes(
    body: &Value,
    tree: &mut BTreeMap<String, Vec<u8>>,
) -> Option<axum::response::Response> {
    let puts = body
        .get("puts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let edits = body
        .get("edits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let line_edits = body
        .get("lineEdits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let inserts = body
        .get("inserts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let patch = body.get("patch").and_then(Value::as_str);
    let deletes: Vec<String> = body
        .get("deletes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let renames: Vec<(String, String)> = body
        .get("renames")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|r| {
                    Some((
                        r.get("from")?.as_str()?.to_string(),
                        r.get("to")?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let touched = puts.len() + edits.len() + line_edits.len() + inserts.len();
    if touched > STUB_MAX_WRITES_EDITS {
        return Some(bad_request(format!(
            "commit exceeds {STUB_MAX_WRITES_EDITS} combined writes, edits, line edits and inserts (got {touched})"
        )));
    }
    if let Some(patch) = patch {
        if touched > 0 || !renames.is_empty() || !deletes.is_empty() {
            return Some(bad_request(
                "a commit carrying patch cannot also carry writes, edits, line edits, inserts, deletes or moves".to_string(),
            ));
        }
        if patch.len() > STUB_MAX_PATCH_BYTES {
            return Some(bad_request(format!(
                "patch is too large ({} bytes, over {STUB_MAX_PATCH_BYTES})",
                patch.len()
            )));
        }
        if patch.trim().is_empty() {
            return Some(bad_request("bad patch: patch is empty".to_string()));
        }
    }
    if let Some(resp) = check_stub_shapes(
        &puts,
        &edits,
        &line_edits,
        &inserts,
        patch,
        &deletes,
        &renames,
    ) {
        return Some(resp);
    }
    // Pins first, against the parent tree: a missing file reads as
    // `<deleted>`, never as a match. Every op kind edits one base blob per
    // file, so pins naming the same file must agree no matter which op
    // kind carries them.
    fn push_pin(
        op: &str,
        path: &str,
        expect: Option<&str>,
        pins: &mut Vec<(String, String)>,
    ) -> Option<axum::response::Response> {
        let expect = expect?;
        if expect.len() != 40 || !expect.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(bad_request(format!(
                "expectBlob in {path} must be a 40-char hex blob id"
            )));
        }
        match pins.iter().find(|(p, _)| p == path) {
            Some((_, seen)) if *seen != expect => Some(bad_request(format!(
                "invalid {op} in {path}: ops on one file must name the same expect_blob"
            ))),
            Some(_) => None,
            None => {
                pins.push((path.to_string(), expect.to_string()));
                None
            }
        }
    }
    let mut pins: Vec<(String, String)> = Vec::new();
    for put in &puts {
        let path = put.get("path").and_then(Value::as_str).unwrap_or("");
        if let Some(resp) = push_pin(
            "put",
            path,
            put.get("expectBlob").and_then(Value::as_str),
            &mut pins,
        ) {
            return Some(resp);
        }
    }
    for e in &edits {
        let path = e.get("path").and_then(Value::as_str).unwrap_or("");
        if let Some(resp) = push_pin(
            "edit",
            path,
            e.get("expectBlob").and_then(Value::as_str),
            &mut pins,
        ) {
            return Some(resp);
        }
    }
    for e in line_edits.iter() {
        let path = e.get("path").and_then(Value::as_str).unwrap_or("");
        if let Some(resp) = push_pin(
            "line edit",
            path,
            e.get("expectBlob").and_then(Value::as_str),
            &mut pins,
        ) {
            return Some(resp);
        }
    }
    for i in inserts.iter() {
        let path = i.get("path").and_then(Value::as_str).unwrap_or("");
        if let Some(resp) = push_pin(
            "insert",
            path,
            i.get("expectBlob").and_then(Value::as_str),
            &mut pins,
        ) {
            return Some(resp);
        }
    }
    for (path, expected) in &pins {
        let current = tree.get(path.as_str()).map(|b| blob_id(b));
        if current.as_deref() != Some(expected.as_str()) {
            return Some(blob_conflict(
                path,
                expected,
                &current.unwrap_or_else(|| "<deleted>".to_string()),
            ));
        }
    }
    // Writes land first, verbatim: the stub stays lax on content shape
    // (binary and oversized puts land, like before) because its job is
    // size and read-budget behavior downstream, not Noite's upload caps.
    // Shape refusals the tests pin (dup writes, mixing, pins, op errors)
    // keep Noite's messages above and below.
    let mut total = 0usize;
    let mut staged: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for put in &puts {
        let Some(path) = put.get("path").and_then(Value::as_str) else {
            continue;
        };
        if put.get("content").and_then(Value::as_str).is_some()
            && put.get("contentBase64").and_then(Value::as_str).is_some()
        {
            return Some(bad_request(format!(
                "{path} carries both content and contentBase64 (exactly one)"
            )));
        }
        let bytes = match (
            put.get("content").and_then(Value::as_str),
            put.get("contentBase64").and_then(Value::as_str),
        ) {
            (None, None) => Vec::new(),
            (Some(text), None) => text.as_bytes().to_vec(),
            (None, Some(b64)) => base64::engine::general_purpose::STANDARD
                .decode(b64)
                .unwrap_or_default(),
            (Some(_), Some(_)) => unreachable!("checked above"),
        };
        total += bytes.len();
        staged.insert(path.to_string(), bytes);
    }
    // Edit ops apply against the parent tree in request order; results
    // accumulate and land atomically.
    if let Some(resp) = apply_stub_edits(&edits, tree, &mut staged, &mut total) {
        return Some(resp);
    }
    if let Some(resp) = apply_stub_line_ops(&line_edits, &inserts, tree, &mut staged, &mut total) {
        return Some(resp);
    }
    if let Some(patch) = patch {
        if let Some(resp) = apply_stub_patch(patch, tree, &mut staged, &mut total) {
            return Some(resp);
        }
    }
    // Moves re-point base blobs; the `to` must be free unless this commit
    // vacates it. Deletes drop base entries that exist.
    for (from, to) in &renames {
        if !tree.contains_key(from) {
            return Some(not_found_path(from));
        }
        if tree.contains_key(to) && !renames.iter().any(|(f, _)| f == to) && !deletes.contains(to) {
            return Some(bad_request(format!("{to} already exists")));
        }
    }
    for path in &deletes {
        if !tree.contains_key(path) {
            return Some(not_found_path(path));
        }
    }
    for (from, to) in renames {
        if let Some(bytes) = tree.remove(&from) {
            tree.insert(to, bytes);
        }
    }
    for (path, bytes) in staged {
        tree.insert(path, bytes);
    }
    for path in deletes {
        tree.remove(&path);
    }
    None
}

async fn promote(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let draft = body
        .get("draft")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let parent = body
        .get("parent")
        .and_then(Value::as_str)
        .map(str::to_string);
    let key = body
        .get("idempotencyKey")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    if let Some(k) = &key {
        if let Some(sha) = project.idem_promote.get(k) {
            let sha = sha.clone();
            return Json(json!({"sha": sha})).into_response();
        }
    }
    let Some(tip) = project.drafts.get(&draft).cloned() else {
        return not_found("stub: no such draft");
    };
    if let Some(p) = &parent {
        if project.main_tip.as_deref() != Some(p.as_str()) {
            return conflict("tip_moved", "stub: tip moved");
        }
    }
    project.main_tip = Some(tip.clone());
    project.drafts.remove(&draft);
    project.queue_production(&tip);
    if let Some(k) = key {
        project.idem_promote.insert(k, tip.clone());
    }
    Json(json!({"sha": tip})).into_response()
}

async fn delete_draft(
    State(state): State<Arc<StubState>>,
    Path((id, draft)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    inner.project_or_create(&id).drafts.remove(&draft);
    StatusCode::NO_CONTENT.into_response()
}

async fn rollback(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let target = body
        .get("sha")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut inner = state.inner.lock().await;
    let at = inner.tick();
    let project = inner.project_or_create(&id);
    let Some(target_sha) = project.resolve(Some(&target)) else {
        return not_found("stub: no such commit");
    };
    let tree = project
        .commits
        .get(&target_sha)
        .map(|c| c.tree.clone())
        .unwrap_or_default();
    let parents: Vec<String> = project.main_tip.clone().into_iter().collect();
    let message = format!("rollback to {target_sha}");
    let sha = commit_id(&tree, &parents, "Outer", "outer@invalid", at, &message);
    project.commits.insert(
        sha.clone(),
        CommitRec {
            sha: sha.clone(),
            parents,
            author_name: "Outer".to_string(),
            author_email: "outer@invalid".to_string(),
            authored_at: at,
            message,
            tree,
        },
    );
    project.main_tip = Some(sha.clone());
    let dep = project.queue_production(&sha);
    state.commits.fetch_add(1, Ordering::SeqCst);
    Json(json!({"sha": sha, "id": dep})).into_response()
}

/// Whether `headers` carry a grant minted for `project_id` with
/// `project:read`: archives are read-scoped, so a deploy-only grant is
/// refused even though other stub routes do not inspect bearer scopes.
async fn archive_is_authorized(state: &StubState, headers: &HeaderMap, project_id: &str) -> bool {
    let Some(token) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
    else {
        return false;
    };
    state.grants.lock().await.iter().any(|grant| {
        grant.bearer == token
            && grant.project_id == project_id
            && grant.scopes.iter().any(|scope| scope == "project:read")
    })
}

async fn archive(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> axum::response::Response {
    if !archive_is_authorized(&state, &headers, &id).await {
        return err(
            StatusCode::FORBIDDEN,
            "forbidden",
            "archives require project:read",
        );
    }
    let rev = body.get("ref").and_then(Value::as_str).map(str::to_string);
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let Some(sha) = project.resolve(rev.as_deref().or(Some("main"))) else {
        return not_found(
            &rev.map(|r| format!("unknown commit {r:?}"))
                .unwrap_or_else(|| "stub: no commits yet".to_string()),
        );
    };
    let size = project
        .commits
        .get(&sha)
        .map(|c| build_zip_bytes(&project.slug, &sha, &c.tree).len() as u64)
        .unwrap_or(0);
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1");
    let expires = (chrono::Utc::now() + chrono::Duration::hours(1))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    Json(json!({
        "sha": sha,
        "sizeBytes": size,
        "url": format!("http://{host}/stub-archive/{id}/{sha}"),
        "expiresAt": expires,
    }))
    .into_response()
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for i in 0..256u32 {
        let mut c = i;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xEDB88320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        table[i as usize] = c;
    }
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc = table[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

/// A stored (uncompressed) zip of the tree under `<slug>-<shortsha>/`.
fn build_zip_bytes(slug: &str, sha: &str, tree: &BTreeMap<String, Vec<u8>>) -> Vec<u8> {
    let prefix = format!("{slug}-{}", &sha[..7.min(sha.len())]);
    let mut out: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();
    for (path, data) in tree {
        let name = format!("{prefix}/{path}");
        let crc = crc32(data);
        let offset = out.len() as u32;
        out.extend_from_slice(&0x04034b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        out.extend_from_slice(&0u16.to_le_bytes()); // time
        out.extend_from_slice(&0u16.to_le_bytes()); // date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        central.extend_from_slice(&0x02014b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra
        central.extend_from_slice(&0u16.to_le_bytes()); // comment
        central.extend_from_slice(&0u16.to_le_bytes()); // disk
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let central_start = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x06054b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(tree.len() as u16).to_le_bytes());
    out.extend_from_slice(&(tree.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&central_start.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment
    out
}

async fn archive_bytes(
    State(state): State<Arc<StubState>>,
    Path((id, sha)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let Some(commit) = project.commits.get(&sha).cloned() else {
        return not_found("stub: no such commit");
    };
    build_zip_bytes(&project.slug, &sha, &commit.tree).into_response()
}

// ---------------------------------------------------------------------------
// Deployments, previews, builds
// ---------------------------------------------------------------------------

fn deploy_json(d: &DeployRec) -> Value {
    json!({
        "id": d.id,
        "sha": d.sha,
        "status": d.status,
        "sourceRef": d.source_ref,
        "targetId": d.target_id,
        "error": null,
    })
}

async fn list_deployments(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let limit: usize = query
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let target_id = query.get("targetId").cloned();
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let deployments: Vec<Value> = project
        .deployments
        .iter()
        .rev()
        .filter(|d| target_id.is_none() || target_id.as_deref() == Some(d.target_id.as_str()))
        .take(limit.clamp(1, 100))
        .map(deploy_json)
        .collect();
    Json(json!({"deployments": deployments, "nextCursor": null})).into_response()
}

async fn trigger_deploy(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let sha = body
        .get("sha")
        .and_then(Value::as_str)
        .unwrap_or(SEED_SHA)
        .to_string();
    let key = body
        .get("idempotencyKey")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    if let Some(k) = &key {
        if let Some(dep_id) = project.idem_deploy.get(k).cloned() {
            if let Some(d) = project.deployments.iter().find(|d| d.id == dep_id) {
                return Json(deploy_json(d)).into_response();
            }
        }
    }
    let dep = project.queue_production(&sha);
    if let Some(k) = &key {
        project.idem_deploy.insert(k.clone(), dep.clone());
    }
    let d = project.deployments.iter().find(|d| d.id == dep).unwrap();
    Json(deploy_json(d)).into_response()
}

async fn get_deployment(
    State(state): State<Arc<StubState>>,
    Path((id, dep)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    match project.deployments.iter().find(|d| d.id == dep) {
        Some(d) => Json(deploy_json(d)).into_response(),
        None => not_found("stub: no such deployment"),
    }
}

async fn deployment_log(
    State(state): State<Arc<StubState>>,
    Path((id, dep)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    if project.deployments.iter().any(|d| d.id == dep) {
        Json(json!({"log": "stub deploy ok\n"})).into_response()
    } else {
        not_found("stub: no such deployment")
    }
}

async fn targets(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let mut out = vec![json!({"id": "prod", "kind": "production"})];
    for target in project.previews.keys() {
        out.push(json!({"id": target, "kind": "preview"}));
    }
    Json(out).into_response()
}

async fn preview_create(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let source_ref = body
        .get("sourceRef")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let Some(sha) = project.resolve(Some(&source_ref)) else {
        return not_found("stub: no such ref");
    };
    let slug = project.slug.clone();
    if let Some(target_id) = project.preview_by_source.get(&source_ref).cloned() {
        let url = format!("https://{slug}.preview.outer.test");
        let dep = project
            .deployments
            .iter()
            .find(|d| d.target_id == target_id)
            .cloned();
        if let Some(d) = dep {
            return Json(json!({
                "target": {"id": target_id},
                "deployment": deploy_json(&d),
                "url": url,
            }))
            .into_response();
        }
    }
    let target_id = format!("prev-{}", project.previews.len() + 1);
    project
        .previews
        .insert(target_id.clone(), source_ref.clone());
    project
        .preview_by_source
        .insert(source_ref.clone(), target_id.clone());
    let dep_id = project.queue_deploy(&sha, &source_ref, &target_id);
    let d = project
        .deployments
        .iter()
        .find(|d| d.id == dep_id)
        .unwrap()
        .clone();
    Json(json!({
        "target": {"id": target_id},
        "deployment": deploy_json(&d),
        "url": format!("https://{slug}.preview.outer.test"),
    }))
    .into_response()
}

async fn preview_delete(
    State(state): State<Arc<StubState>>,
    Path((id, target)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    match project.previews.remove(&target) {
        Some(source_ref) => {
            project.preview_by_source.remove(&source_ref);
            StatusCode::NO_CONTENT.into_response()
        }
        None => not_found("stub: no such preview"),
    }
}

fn build_json(b: &BuildRec) -> Value {
    json!({"id": b.id, "sha": b.sha, "status": b.status, "error": null, "logTruncated": false})
}

async fn build_create(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let source_ref = body
        .get("ref")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let key = body
        .get("idempotencyKey")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    if let Some(k) = &key {
        if let Some(bid) = project.idem_builds.get(k).cloned() {
            if let Some(b) = project.builds.get(&bid) {
                return Json(build_json(b)).into_response();
            }
        }
    }
    let sha = project
        .resolve(Some(&source_ref))
        .unwrap_or_else(|| source_ref.clone());
    let bid = format!("build-{}", project.builds.len() + 1);
    let failure = state.build_failure.lock().await.clone();
    let rec = BuildRec {
        id: bid.clone(),
        sha,
        status: if failure.is_some() {
            "failed".to_string()
        } else {
            "success".to_string()
        },
        log: failure.unwrap_or_else(|| "stub build ok\n".to_string()),
    };
    project.builds.insert(bid.clone(), rec.clone());
    if let Some(k) = key {
        project.idem_builds.insert(k, bid);
    }
    Json(build_json(&rec)).into_response()
}

async fn build_get(
    State(state): State<Arc<StubState>>,
    Path((id, build)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    match project.builds.get(&build) {
        Some(b) => Json(build_json(b)).into_response(),
        None => not_found("stub: no such build"),
    }
}

async fn build_log(
    State(state): State<Arc<StubState>>,
    Path((id, build)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let offset: usize = query
        .get("offset")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let Some(b) = project.builds.get(&build) else {
        return not_found("stub: no such build");
    };
    let slice = &b.log[offset.min(b.log.len())..];
    Json(json!({
        "log": slice,
        "truncated": false,
        "nextOffset": b.log.len(),
        "eof": true,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Observe: logs / metrics / errors
// ---------------------------------------------------------------------------

const STUB_LOG_ENTRIES: [(i64, &str, &str); 3] = [
    (11, "stdout", "hello hosted"),
    (12, "stderr", "ERROR hosted boom"),
    (13, "stdout", "hosted tail"),
];

async fn log_entries(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    state
        .observe_queries
        .lock()
        .await
        .push(format!("logs/entries?{query:?}"));
    if state.fail_observe.load(Ordering::SeqCst) {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "stub: observe failed",
        );
    }
    let limit: usize = query
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let since: Option<i64> = query.get("sinceSeq").and_then(|v| v.parse().ok());
    let before: Option<i64> = query.get("beforeSeq").and_then(|v| v.parse().ok());
    let q = query.get("q").cloned();
    let stream_q = query.get("stream").cloned();
    let level_q = query.get("level").cloned();
    let from_ms: Option<i64> = query.get("fromMs").and_then(|v| v.parse().ok());
    let to_ms: Option<i64> = query.get("toMs").and_then(|v| v.parse().ok());

    let seeded: Vec<(i64, i64, String, String)> = {
        let mut inner = state.inner.lock().await;
        inner.project_or_create(&id).seeded_logs.clone()
    };
    let source: Vec<(i64, i64, String, String)> = if seeded.is_empty() {
        STUB_LOG_ENTRIES
            .iter()
            .map(|(seq, stream, body)| {
                (
                    *seq,
                    1_700_000_000_000_000i64 + seq * 1_000_000,
                    stream.to_string(),
                    body.to_string(),
                )
            })
            .collect()
    } else {
        seeded
    };
    let mut entries: Vec<(i64, i64, String, String)> = source
        .into_iter()
        .filter(|(seq, ts_us, stream, body)| {
            since.is_none_or(|s| *seq > s)
                && before.is_none_or(|b| *seq < b)
                && q.as_ref()
                    .is_none_or(|qq| body.to_lowercase().contains(&qq.to_lowercase()))
                && stream_q.as_ref().is_none_or(|s| stream == s)
                && level_q
                    .as_ref()
                    .is_none_or(|l| body.to_uppercase().contains(&l.to_uppercase()))
                && from_ms.is_none_or(|f| *ts_us >= f * 1000)
                && to_ms.is_none_or(|t| *ts_us <= t * 1000)
        })
        .collect();
    entries.sort_by_key(|(seq, _, _, _)| *seq);
    if since.is_none() {
        let skip = entries.len().saturating_sub(limit);
        entries.drain(..skip);
    } else {
        entries.truncate(limit);
    }
    let out: Vec<Value> = entries
        .into_iter()
        .map(|(seq, ts_us, stream, body)| {
            json!({"seq": seq, "tsUs": ts_us, "stream": stream, "body": body})
        })
        .collect();
    Json(out).into_response()
}

async fn metrics_summary(
    State(state): State<Arc<StubState>>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    state
        .observe_queries
        .lock()
        .await
        .push(format!("metrics/summary?{query:?}"));
    if state.fail_observe.load(Ordering::SeqCst) {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "stub: observe failed",
        )
        .into_response();
    }
    let hour_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64 / 3_600_000 * 3_600_000)
        .unwrap_or(1_700_000_000_000);
    Json(json!({
        "requests": 120, "visitors": 30, "s4xx": 5, "s5xx": 6,
        "p50Ms": 42, "p95Ms": 180,
        "buckets": [{"hour": hour_ms, "requests": 120, "s4xx": 5, "s5xx": 6}],
        "topPaths": [
            {"path": "/", "requests": 100, "s5xx": 6},
            {"path": "/about", "requests": 20, "s5xx": 0}
        ],
        "traffic": {"pageviews": 90, "visitors": 25, "top": {
            "page": [{"key": "/", "pageviews": 50, "visitors": 10}],
            "referrer": [{"key": "(direct)", "pageviews": 90, "visitors": 25}],
            "utmSource": [{"key": "news", "pageviews": 3, "visitors": 2}],
            "country": [], "device": [], "browser": []
        }}
    }))
    .into_response()
}

fn issue_json(i: &IssueRec) -> Value {
    json!({
        "fingerprint": i.fingerprint,
        "message": i.message,
        "culprit": i.culprit,
        "source": i.source,
        "count": i.count,
        "firstSeenUs": i.first_seen_us,
        "lastSeenUs": i.last_seen_us,
        "status": i.status,
        "regressed": i.regressed,
        "statusAtUs": i.status_at_us,
    })
}

async fn errors_overview(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let status_q = query
        .get("status")
        .cloned()
        .unwrap_or_else(|| "all".to_string());
    let source_q = query.get("source").cloned();
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let filtered: Vec<&IssueRec> = project
        .issues
        .iter()
        .filter(|i| {
            (status_q == "all" || i.status == status_q)
                && source_q.as_ref().is_none_or(|s| {
                    if s == "server" {
                        i.source != "browser"
                    } else {
                        i.source == *s
                    }
                })
        })
        .collect();
    let counts = |status: &str| filtered.iter().filter(|i| i.status == status).count() as i64;
    let mut issues: Vec<Value> = filtered.iter().map(|i| issue_json(i)).collect();
    issues.sort_by(|a, b| {
        b.get("lastSeenUs")
            .and_then(Value::as_i64)
            .cmp(&a.get("lastSeenUs").and_then(Value::as_i64))
    });
    Json(json!({
        "issues": issues,
        "counts": {"open": counts("open"), "resolved": counts("resolved"), "ignored": counts("ignored")},
        "s5xxLastHour": 0,
    }))
    .into_response()
}

async fn error_detail(
    State(state): State<Arc<StubState>>,
    Path((id, fp)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let Some(issue) = project.issues.iter().find(|i| i.fingerprint == fp).cloned() else {
        return not_found("stub: unknown issue");
    };
    let mut issue_value = issue_json(&issue);
    issue_value["hourly"] = json!(issue.hourly);
    let start_ms = (issue.last_seen_us / 1000) - 23 * 3_600_000;
    let start_ms = start_ms - start_ms.rem_euclid(3_600_000);
    Json(json!({
        "issue": issue_value,
        "events": issue.events,
        "hourlyStartMs": start_ms,
    }))
    .into_response()
}

async fn errors_triage(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let fps: Vec<String> = body
        .get("fingerprints")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let status = body
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("resolved")
        .to_string();
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let mut updated = 0u64;
    for issue in project.issues.iter_mut() {
        if fps.contains(&issue.fingerprint) {
            issue.status = status.clone();
            issue.status_at_us = Some(chrono::Utc::now().timestamp_micros());
            updated += 1;
        }
    }
    Json(json!({"updated": updated})).into_response()
}

// ---------------------------------------------------------------------------
// D1 over in-memory SQLite pools
// ---------------------------------------------------------------------------

async fn db_pool(inner: &mut Inner, project_id: &str, database: &str) -> SqlitePool {
    let project = inner.project_or_create(project_id);
    if let Some(pool) = project.dbs.get(database) {
        return pool.clone();
    }
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("stub d1 pool");
    project.dbs.insert(database.to_string(), pool.clone());
    pool
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn cell_string(row: &sqlx::sqlite::SqliteRow, idx: usize) -> Option<String> {
    use sqlx::{TypeInfo, ValueRef};
    let value = row.try_get_raw(idx).ok()?;
    if value.is_null() {
        return None;
    }
    match value.type_info().name() {
        "INTEGER" => row.try_get::<i64, _>(idx).ok().map(|v| v.to_string()),
        "REAL" => row.try_get::<f64, _>(idx).ok().map(|v| {
            if v == v.trunc() && v.abs() < 1e15 {
                format!("{}", v as i64)
            } else {
                v.to_string()
            }
        }),
        "BLOB" => row
            .try_get::<Vec<u8>, _>(idx)
            .ok()
            .map(|b| String::from_utf8_lossy(&b).into_owned()),
        _ => row.try_get::<String, _>(idx).ok(),
    }
}

fn cell_json(row: &sqlx::sqlite::SqliteRow, idx: usize) -> Value {
    use sqlx::{TypeInfo, ValueRef};
    let Ok(value) = row.try_get_raw(idx) else {
        return Value::Null;
    };
    if value.is_null() {
        return Value::Null;
    }
    match value.type_info().name() {
        "INTEGER" => row
            .try_get::<i64, _>(idx)
            .map(Value::from)
            .unwrap_or(Value::Null),
        "REAL" => row
            .try_get::<f64, _>(idx)
            .map(|v| {
                serde_json::Number::from_f64(v)
                    .map(Value::Number)
                    .unwrap_or(Value::Null)
            })
            .unwrap_or(Value::Null),
        "BLOB" => row
            .try_get::<Vec<u8>, _>(idx)
            .map(|b| json!({"$blob": base64::engine::general_purpose::STANDARD.encode(b)}))
            .unwrap_or(Value::Null),
        _ => row
            .try_get::<String, _>(idx)
            .map(Value::String)
            .unwrap_or(Value::Null),
    }
}

async fn table_columns(pool: &SqlitePool, table: &str) -> Result<Vec<String>, sqlx::Error> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "PRAGMA table_info({})",
        quote_ident(table)
    )))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|r| r.try_get::<String, _>("name").unwrap_or_default())
        .filter(|n| !n.is_empty())
        .collect())
}

async fn d1_databases(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let mut names: Vec<String> = project.dbs.keys().cloned().collect();
    for derived in project.config_databases() {
        if !names.contains(&derived) {
            names.push(derived);
        }
    }
    names.sort();
    Json(json!({"databases": names})).into_response()
}

async fn d1_tables(
    State(state): State<Arc<StubState>>,
    Path((id, db)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    if !project.dbs.contains_key(&db) && !project.config_databases().contains(&db) {
        return not_found(&format!("stub: no such database {db:?}"));
    }
    let pool = db_pool(&mut inner, &id, &db).await;
    let rows = sqlx::query(
        "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    let mut tables = Vec::new();
    for row in &rows {
        let name: String = row.try_get("name").unwrap_or_default();
        let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM {}",
            quote_ident(&name)
        )))
        .fetch_one(&pool)
        .await
        .unwrap_or(0);
        tables.push(json!({"name": name, "rowCount": count}));
    }
    Json(json!({"databaseId": db, "tables": tables})).into_response()
}

async fn d1_schema(
    State(state): State<Arc<StubState>>,
    Path((id, db, table)): Path<(String, String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let pool = db_pool(&mut inner, &id, &db).await;
    let cols = table_columns(&pool, &table).await.unwrap_or_default();
    if cols.is_empty() {
        return not_found("stub: no such table");
    }
    let info = sqlx::query(sqlx::AssertSqlSafe(format!(
        "PRAGMA table_info({})",
        quote_ident(&table)
    )))
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    let columns: Vec<Value> = info
        .iter()
        .map(|r| {
            json!({
                "name": r.try_get::<String, _>("name").unwrap_or_default(),
                "type": r.try_get::<String, _>("type").unwrap_or_default(),
                "notNull": r.try_get::<bool, _>("notnull").unwrap_or(false),
                "defaultValue": r.try_get::<Option<String>, _>("dflt_value").unwrap_or(None),
                "pk": r.try_get::<i64, _>("pk").unwrap_or(0),
            })
        })
        .collect();
    let fks = sqlx::query(sqlx::AssertSqlSafe(format!(
        "PRAGMA foreign_key_list({})",
        quote_ident(&table)
    )))
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    let foreign_keys: Vec<Value> = fks
        .iter()
        .map(|r| {
            json!({
                "from": r.try_get::<String, _>("from").unwrap_or_default(),
                "table": r.try_get::<String, _>("table").unwrap_or_default(),
                "to": r.try_get::<String, _>("to").unwrap_or_default(),
            })
        })
        .collect();
    let index_rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "PRAGMA index_list({})",
        quote_ident(&table)
    )))
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    let mut indexes = Vec::new();
    for r in &index_rows {
        let iname: String = r.try_get("name").unwrap_or_default();
        let cols_rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "PRAGMA index_info({})",
            quote_ident(&iname)
        )))
        .fetch_all(&pool)
        .await
        .unwrap_or_default();
        let cols: Vec<String> = cols_rows
            .iter()
            .map(|c| c.try_get::<String, _>("name").unwrap_or_default())
            .collect();
        indexes.push(json!({
            "name": iname,
            "unique": r.try_get::<bool, _>("unique").unwrap_or(false),
            "columns": cols,
        }));
    }
    let sql_text: Option<String> =
        sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE type='table' AND name = ?1")
            .bind(&table)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten()
            .flatten();
    Json(json!({
        "table": table,
        "columns": columns,
        "foreignKeys": foreign_keys,
        "indexes": indexes,
        "sql": sql_text,
    }))
    .into_response()
}

async fn d1_rows(
    State(state): State<Arc<StubState>>,
    Path((id, db, table)): Path<(String, String, String)>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let pool = db_pool(&mut inner, &id, &db).await;
    let cols = match table_columns(&pool, &table).await {
        Ok(c) if !c.is_empty() => c,
        _ => return not_found("stub: no such table"),
    };
    let page: i64 = body.get("page").and_then(Value::as_i64).unwrap_or(0);
    let page_size: i64 = body.get("page_size").and_then(Value::as_i64).unwrap_or(50);
    let page_size = page_size.clamp(1, 500);
    let page = page.max(0);
    let mut sql = format!("SELECT * FROM {}", quote_ident(&table));
    let mut clauses: Vec<String> = Vec::new();
    let mut binds: Vec<String> = Vec::new();
    if let Some(filters) = body.get("filters").and_then(Value::as_array) {
        for f in filters {
            let col = f.get("column").and_then(Value::as_str).unwrap_or_default();
            if !cols.iter().any(|c| c == col) {
                return err(
                    StatusCode::BAD_REQUEST,
                    "bad_query",
                    &format!("stub: no such column {col:?}"),
                );
            }
            let op = f.get("op").and_then(Value::as_str).unwrap_or("eq");
            let val = f.get("value").and_then(Value::as_str).unwrap_or_default();
            let qc = quote_ident(col);
            match op {
                "eq" => clauses.push(format!("{qc} = ?")),
                "neq" => clauses.push(format!("{qc} != ?")),
                "lt" => clauses.push(format!("{qc} < ?")),
                "lte" => clauses.push(format!("{qc} <= ?")),
                "gt" => clauses.push(format!("{qc} > ?")),
                "gte" => clauses.push(format!("{qc} >= ?")),
                "like" => clauses.push(format!("{qc} LIKE ?")),
                "is_null" => clauses.push(format!("{qc} IS NULL")),
                "not_null" => clauses.push(format!("{qc} IS NOT NULL")),
                _ => clauses.push(format!("{qc} = ?")),
            }
            if !matches!(op, "is_null" | "not_null") {
                binds.push(val.to_string());
            }
        }
    }
    if let Some(search) = body.get("search").and_then(Value::as_str) {
        if !search.is_empty() {
            let ors: Vec<String> = cols
                .iter()
                .map(|c| format!("{} LIKE ?", quote_ident(c)))
                .collect();
            clauses.push(format!("({})", ors.join(" OR ")));
            for _ in &cols {
                binds.push(format!("%{search}%"));
            }
        }
    }
    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }
    // Count with the same WHERE but no order/limit.
    let count_sql = format!(
        "SELECT COUNT(*) FROM {} {}",
        quote_ident(&table),
        if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        }
    );
    let mut count_q = sqlx::query(sqlx::AssertSqlSafe(count_sql));
    for b in &binds {
        count_q = count_q.bind(b);
    }
    let total: i64 = count_q
        .fetch_one(&pool)
        .await
        .map(|r| r.try_get(0).unwrap_or(0))
        .unwrap_or(0);
    if let Some(sort) = body.get("sort") {
        if !sort.is_null() {
            let col = sort
                .get("column")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if cols.iter().any(|c| c == col) {
                let desc = sort.get("desc").and_then(Value::as_bool).unwrap_or(false);
                sql.push_str(&format!(
                    " ORDER BY {} {}",
                    quote_ident(col),
                    if desc { "DESC" } else { "ASC" }
                ));
            }
        }
    }
    sql.push_str(&format!(" LIMIT {page_size} OFFSET {}", page * page_size));
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql));
    for b in &binds {
        q = q.bind(b);
    }
    let rows = match q.fetch_all(&pool).await {
        Ok(r) => r,
        Err(e) => {
            return err(StatusCode::BAD_REQUEST, "bad_query", &format!("stub: {e}"));
        }
    };
    let out_rows: Vec<Vec<Option<String>>> = rows
        .iter()
        .map(|r| (0..cols.len()).map(|i| cell_string(r, i)).collect())
        .collect();
    Json(json!({
        "table": table,
        "columns": cols,
        "rows": out_rows,
        "total": total,
        "page": page,
        "pageSize": page_size,
    }))
    .into_response()
}

fn json_to_bind(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

async fn d1_write(
    State(state): State<Arc<StubState>>,
    Path((id, db)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let op = body
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or("insert")
        .to_string();
    let table = body
        .get("table")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let key: serde_json::Map<String, Value> = body
        .get("key")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let values: serde_json::Map<String, Value> = body
        .get("values")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut inner = state.inner.lock().await;
    let pool = db_pool(&mut inner, &id, &db).await;
    let cols = match table_columns(&pool, &table).await {
        Ok(c) if !c.is_empty() => c,
        _ => return not_found("stub: no such table"),
    };
    let unknown = values.keys().find(|k| !cols.iter().any(|c| c == *k));
    if let Some(bad) = unknown {
        return err(
            StatusCode::BAD_REQUEST,
            "bad_query",
            &format!("stub: no such column {bad:?}"),
        );
    }
    let result = match op.as_str() {
        "update" => {
            let sets: Vec<String> = values
                .keys()
                .map(|k| format!("{} = ?", quote_ident(k)))
                .collect();
            let wheres: Vec<String> = key
                .keys()
                .map(|k| format!("{} = ?", quote_ident(k)))
                .collect();
            let mut sql = format!("UPDATE {} SET {}", quote_ident(&table), sets.join(", "));
            if !wheres.is_empty() {
                sql.push_str(&format!(" WHERE {}", wheres.join(" AND ")));
            }
            let mut q = sqlx::query(sqlx::AssertSqlSafe(sql));
            for v in values.values() {
                q = q.bind(json_to_bind(v));
            }
            for v in key.values() {
                q = q.bind(json_to_bind(v));
            }
            q.execute(&pool).await
        }
        "delete" => {
            let wheres: Vec<String> = key
                .keys()
                .map(|k| format!("{} = ?", quote_ident(k)))
                .collect();
            let mut sql = format!("DELETE FROM {}", quote_ident(&table));
            if !wheres.is_empty() {
                sql.push_str(&format!(" WHERE {}", wheres.join(" AND ")));
            }
            let mut q = sqlx::query(sqlx::AssertSqlSafe(sql));
            for v in key.values() {
                q = q.bind(json_to_bind(v));
            }
            q.execute(&pool).await
        }
        _ => {
            let colnames: Vec<String> = values.keys().map(|k| quote_ident(k)).collect();
            let placeholders: Vec<&str> = values.keys().map(|_| "?").collect();
            let sql = format!(
                "INSERT INTO {} ({}) VALUES ({})",
                quote_ident(&table),
                colnames.join(", "),
                placeholders.join(", ")
            );
            let mut q = sqlx::query(sqlx::AssertSqlSafe(sql));
            for v in values.values() {
                q = q.bind(json_to_bind(v));
            }
            q.execute(&pool).await
        }
    };
    match result {
        Ok(out) => Json(json!({"ok": true, "deleted": out.rows_affected()})).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, "bad_query", &format!("stub: {e}")),
    }
}

async fn d1_delete_rows(
    State(state): State<Arc<StubState>>,
    Path((id, db)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let table = body
        .get("table")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let keys: Vec<Value> = body
        .get("keys")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut inner = state.inner.lock().await;
    let pool = db_pool(&mut inner, &id, &db).await;
    let cols_ok = table_columns(&pool, &table)
        .await
        .map(|c| !c.is_empty())
        .unwrap_or(false);
    if !cols_ok {
        return not_found("stub: no such table");
    }
    let mut deleted = 0u64;
    for key in &keys {
        let Some(map) = key.as_object() else { continue };
        let wheres: Vec<String> = map
            .keys()
            .map(|k| format!("{} = ?", quote_ident(k)))
            .collect();
        let mut sql = format!("DELETE FROM {}", quote_ident(&table));
        if !wheres.is_empty() {
            sql.push_str(&format!(" WHERE {}", wheres.join(" AND ")));
        }
        let mut q = sqlx::query(sqlx::AssertSqlSafe(sql));
        for v in map.values() {
            q = q.bind(json_to_bind(v));
        }
        match q.execute(&pool).await {
            Ok(out) => deleted += out.rows_affected(),
            Err(e) => {
                return err(StatusCode::BAD_REQUEST, "bad_query", &format!("stub: {e}"));
            }
        }
    }
    Json(json!({"ok": true, "deleted": deleted})).into_response()
}

async fn d1_query(
    State(state): State<Arc<StubState>>,
    Path((id, db)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let sql_text = body
        .get("sql")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let max_rows: usize = body.get("maxRows").and_then(Value::as_u64).unwrap_or(100) as usize;
    let mut inner = state.inner.lock().await;
    let pool = db_pool(&mut inner, &id, &db).await;
    let trimmed = sql_text.trim().trim_end_matches(';').trim();
    let head = trimmed
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_uppercase();
    if head == "SELECT" || head == "WITH" || head == "PRAGMA" {
        match sqlx::query(sqlx::AssertSqlSafe(trimmed.to_string()))
            .fetch_all(&pool)
            .await
        {
            Ok(rows) => {
                let columns: Vec<String> = rows
                    .first()
                    .map(|r| {
                        r.columns()
                            .iter()
                            .map(|c| c.name().to_string())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let truncated = rows.len() > max_rows;
                let out: Vec<Vec<Option<String>>> = rows
                    .iter()
                    .take(max_rows)
                    .map(|r| (0..columns.len()).map(|i| cell_string(r, i)).collect())
                    .collect();
                Json(json!({"columns": columns, "rows": out, "truncated": truncated}))
                    .into_response()
            }
            Err(e) => err(StatusCode::BAD_REQUEST, "bad_query", &format!("stub: {e}")),
        }
    } else {
        match sqlx::query(sqlx::AssertSqlSafe(trimmed.to_string()))
            .execute(&pool)
            .await
        {
            Ok(_) => Json(json!({"columns": [], "rows": [], "truncated": false})).into_response(),
            Err(e) => err(StatusCode::BAD_REQUEST, "bad_query", &format!("stub: {e}")),
        }
    }
}

// --- Snapshots -------------------------------------------------------------

#[allow(dead_code)]
fn snapshot_sql_text(dump: &[(String, Vec<Vec<Value>>)]) -> String {
    let mut out = String::new();
    for (create_sql, rows) in dump {
        out.push_str(create_sql);
        out.push_str(";\n");
        for row in rows {
            let vals: Vec<String> = row
                .iter()
                .map(|v| match v {
                    Value::Null => "NULL".to_string(),
                    Value::Bool(b) => b.to_string(),
                    Value::Number(n) => n.to_string(),
                    Value::String(s) => format!("'{}'", s.replace('\'', "''")),
                    Value::Array(_) | Value::Object(_) => {
                        format!("'{}'", v.to_string().replace('\'', "''"))
                    }
                })
                .collect();
            out.push_str(&format!(
                "INSERT INTO __rows__ VALUES ({});\n",
                vals.join(", ")
            ));
            let _ = &out;
        }
    }
    out
}

fn snapshot_wire(s: &SnapshotRec) -> Value {
    json!({
        "id": s.id,
        "database": s.database,
        "note": s.note,
        "createdAt": s.created_at,
        "sizeBytes": s.sql.len() as i64,
    })
}

async fn capture_dump(pool: &SqlitePool) -> Vec<(String, Vec<Vec<Value>>)> {
    let tables = sqlx::query(
        "SELECT name, sql FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut dump = Vec::new();
    for t in &tables {
        let name: String = t.try_get("name").unwrap_or_default();
        let create_sql: String = t.try_get("sql").unwrap_or_default();
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT * FROM {}",
            quote_ident(&name)
        )))
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        let width = rows.first().map(|r| r.columns().len()).unwrap_or(0);
        let values: Vec<Vec<Value>> = rows
            .iter()
            .map(|r| (0..width).map(|i| cell_json(r, i)).collect())
            .collect();
        dump.push((format!("{create_sql} /*table:{name}*/"), values));
    }
    dump
}

fn dump_to_sql(dump: &[(String, Vec<Vec<Value>>)]) -> String {
    let mut out = String::new();
    for (create_sql, rows) in dump {
        let bare = create_sql.split(" /*table:").next().unwrap_or(create_sql);
        out.push_str(bare);
        out.push_str(";\n");
        let table = create_sql
            .split("/*table:")
            .nth(1)
            .and_then(|s| s.strip_suffix("*/"))
            .unwrap_or("");
        for row in rows {
            let vals: Vec<String> = row
                .iter()
                .map(|v| match v {
                    Value::Null => "NULL".to_string(),
                    Value::Bool(b) => b.to_string(),
                    Value::Number(n) => n.to_string(),
                    Value::String(s) => format!("'{}'", s.replace('\'', "''")),
                    Value::Object(o) if o.contains_key("$blob") => {
                        let b64 = o.get("$blob").and_then(Value::as_str).unwrap_or("");
                        let bytes = base64::engine::general_purpose::STANDARD
                            .decode(b64)
                            .unwrap_or_default();
                        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
                        format!("X'{hex}'")
                    }
                    other => format!("'{}'", other.to_string().replace('\'', "''")),
                })
                .collect();
            out.push_str(&format!(
                "INSERT INTO {} VALUES ({});\n",
                quote_ident(table),
                vals.join(", ")
            ));
        }
    }
    out
}

async fn snapshot_list(
    State(state): State<Arc<StubState>>,
    Path((id, db)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    // Ensure the database exists (empty) so listing works pre-seed.
    let _ = db_pool(&mut inner, &id, &db).await;
    let rows: Vec<Value> = inner
        .snapshots
        .iter()
        .filter(|s| s.project_id == id && s.database == db)
        .map(snapshot_wire)
        .collect();
    Json(json!({"snapshots": rows, "nextCursor": null})).into_response()
}

async fn snapshot_create(
    State(state): State<Arc<StubState>>,
    Path((id, db)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let note = body
        .get("note")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut inner = state.inner.lock().await;
    let pool = db_pool(&mut inner, &id, &db).await;
    let dump = capture_dump(&pool).await;
    let sql = dump_to_sql(&dump);
    inner.next_snapshot += 1;
    let snap = SnapshotRec {
        id: format!("snap-{}", inner.next_snapshot),
        project_id: id.clone(),
        database: db.clone(),
        note,
        created_at: now_iso(),
        sql,
    };
    let wire = snapshot_wire(&snap);
    inner.snapshots.push(snap);
    Json(wire).into_response()
}

async fn snapshot_find(
    state: &Arc<StubState>,
    project_id: &str,
    db: &str,
    snap_id: &str,
) -> Option<SnapshotRec> {
    let inner = state.inner.lock().await;
    inner
        .snapshots
        .iter()
        .find(|s| s.id == snap_id && s.project_id == project_id && s.database == db)
        .cloned()
}

async fn snapshot_download(
    State(state): State<Arc<StubState>>,
    Path((id, db, snap)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> axum::response::Response {
    let Some(rec) = snapshot_find(&state, &id, &db, &snap).await else {
        return not_found("stub: no such snapshot");
    };
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1");
    let mut wire = snapshot_wire(&rec);
    wire["downloadUrl"] = json!(format!("http://{host}/stub-object/{}", rec.id));
    wire["expiresAt"] = json!("2030-01-01T00:00:00Z");
    Json(wire).into_response()
}

async fn object_bytes(
    State(state): State<Arc<StubState>>,
    Path(snap): Path<String>,
) -> axum::response::Response {
    let inner = state.inner.lock().await;
    match inner.snapshots.iter().find(|r| r.id == snap) {
        Some(rec) => rec.sql.clone().into_bytes().into_response(),
        None => not_found("stub: no such object"),
    }
}

async fn snapshot_restore(
    State(state): State<Arc<StubState>>,
    Path((id, db, snap)): Path<(String, String, String)>,
) -> axum::response::Response {
    let Some(rec) = snapshot_find(&state, &id, &db, &snap).await else {
        return not_found("stub: no such snapshot");
    };
    let mut inner = state.inner.lock().await;
    let pool = db_pool(&mut inner, &id, &db).await;
    // Pre-restore snapshot of the current content.
    let pre_dump = capture_dump(&pool).await;
    let pre_sql = dump_to_sql(&pre_dump);
    inner.next_snapshot += 1;
    let pre = SnapshotRec {
        id: format!("snap-{}", inner.next_snapshot),
        project_id: id.clone(),
        database: db.clone(),
        note: "pre-restore".to_string(),
        created_at: now_iso(),
        sql: pre_sql,
    };
    let pre_wire = snapshot_wire(&pre);
    inner.snapshots.push(pre);
    // Drop existing tables, then recreate + insert.
    let tables = sqlx::query(
        "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
    )
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    for t in &tables {
        let name: String = t.try_get("name").unwrap_or_default();
        let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP TABLE IF EXISTS {}",
            quote_ident(&name)
        )))
        .execute(&pool)
        .await;
    }
    for stmt in rec.sql.split(";\n") {
        let stmt = stmt.trim();
        if !stmt.is_empty() {
            let _ = sqlx::query(sqlx::AssertSqlSafe(stmt.to_string()))
                .execute(&pool)
                .await;
        }
    }
    Json(json!({"restored": snapshot_wire(&rec), "preRestore": pre_wire})).into_response()
}

async fn snapshot_delete(
    State(state): State<Arc<StubState>>,
    Path((id, db, snap)): Path<(String, String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let before = inner.snapshots.len();
    inner
        .snapshots
        .retain(|r| !(r.id == snap && r.project_id == id && r.database == db));
    if inner.snapshots.len() != before {
        StatusCode::NO_CONTENT.into_response()
    } else {
        not_found("stub: no such snapshot")
    }
}

// ---------------------------------------------------------------------------
// R2 / Durable Objects
// ---------------------------------------------------------------------------

fn r2_object_json(bucket: &str, key: &str, rec: &R2Rec) -> Value {
    let etag = format!("\"{}\"", md5_like(&rec.bytes));
    json!({
        "key": key,
        "name": key.rsplit('/').next().unwrap_or(key),
        "size": rec.bytes.len() as i64,
        "lastModified": rec.last_modified,
        "contentType": rec.content_type,
        "etag": etag,
        "_bucket": bucket,
    })
}

fn md5_like(bytes: &[u8]) -> String {
    // Not a real MD5: a stable hex_etag derived from the SHA-1.
    sha1_hex(bytes)[..32].to_string()
}

async fn r2_buckets(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let mut names: Vec<String> = project.r2.keys().cloned().collect();
    for derived in project.config_databases() {
        // Config-derived names are bucket names only when they came from
        // r2_buckets; config_databases mixes D1 bindings too, so only
        // include names that look like buckets is impossible to know.
        // Keep the store authoritative: derived names are added by
        // tests through uploads/seeds.
        let _ = derived;
    }
    names.sort();
    Json(json!({"buckets": names})).into_response()
}

async fn r2_list(
    State(state): State<Arc<StubState>>,
    Path((id, bucket)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let prefix = query.get("prefix").cloned().unwrap_or_default();
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let objects_map = project.r2.get(&bucket).cloned().unwrap_or_default();
    let mut folders_map: BTreeMap<String, ()> = BTreeMap::new();
    let mut objects = Vec::new();
    for (key, rec) in &objects_map {
        if !key.starts_with(&prefix) {
            continue;
        }
        let rest = &key[prefix.len()..];
        if let Some(slash) = rest.find('/') {
            let folder = &rest[..slash];
            folders_map.insert(format!("{prefix}{folder}/"), ());
        } else {
            objects.push(r2_object_json(&bucket, key, rec));
        }
    }
    let folders: Vec<Value> = folders_map
        .keys()
        .map(|p| {
            json!({
                "name": p.trim_end_matches('/').rsplit('/').next().unwrap_or(p),
                "prefix": p,
            })
        })
        .collect();
    // Strip the internal _bucket marker.
    for o in &mut objects {
        o.as_object_mut().map(|m| m.remove("_bucket"));
    }
    Json(json!({
        "bucket": bucket,
        "prefix": prefix,
        "folders": folders,
        "objects": objects,
        "nextCursor": null,
    }))
    .into_response()
}

async fn r2_file(
    State(state): State<Arc<StubState>>,
    Path((id, bucket)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let key = query.get("key").cloned().unwrap_or_default();
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let Some(rec) = project.r2.get(&bucket).and_then(|m| m.get(&key)) else {
        return not_found("stub: no such object");
    };
    let text = std::str::from_utf8(&rec.bytes).ok().map(str::to_string);
    let truncated = rec.bytes.len() > 256 * 1024;
    Json(json!({
        "key": key,
        "size": rec.bytes.len() as i64,
        "truncated": truncated,
        "contentType": rec.content_type,
        "text": if truncated { None } else { text },
    }))
    .into_response()
}

async fn r2_upload(
    State(state): State<Arc<StubState>>,
    Path((id, bucket)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let key = query.get("key").cloned().unwrap_or_default();
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    project.r2.entry(bucket.clone()).or_default().insert(
        key.clone(),
        R2Rec {
            bytes: body.to_vec(),
            content_type,
            last_modified: now_iso(),
        },
    );
    Json(json!({"ok": true, "key": key, "bytes": body.len()})).into_response()
}

async fn r2_raw(
    State(state): State<Arc<StubState>>,
    Path((id, bucket)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let key = query.get("key").cloned().unwrap_or_default();
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let Some(rec) = project.r2.get(&bucket).and_then(|m| m.get(&key)) else {
        return not_found("stub: no such object");
    };
    let mut resp = rec.bytes.clone().into_response();
    if let Some(ct) = &rec.content_type {
        resp.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_str(ct).unwrap_or_else(|_| {
                axum::http::HeaderValue::from_static("application/octet-stream")
            }),
        );
    }
    resp
}

async fn r2_delete(
    State(state): State<Arc<StubState>>,
    Path((id, bucket)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let keys: Vec<String> = body
        .get("keys")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    let mut deleted = 0u64;
    if let Some(map) = project.r2.get_mut(&bucket) {
        for k in &keys {
            if map.remove(k).is_some() {
                deleted += 1;
            }
        }
    }
    Json(json!({"ok": true, "deleted": deleted})).into_response()
}

async fn do_classes(
    State(state): State<Arc<StubState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let classes = inner.project_or_create(&id).do_classes.clone();
    Json(json!({"classes": classes})).into_response()
}

async fn do_instances(
    State(state): State<Arc<StubState>>,
    Path((id, class)): Path<(String, String)>,
) -> axum::response::Response {
    let mut inner = state.inner.lock().await;
    let project = inner.project_or_create(&id);
    if !project.do_classes.contains(&class) {
        return not_found(&format!("stub: no such Durable Object class {class:?}"));
    }
    Json(json!({"className": class, "instances": [], "truncated": false})).into_response()
}

// ---------------------------------------------------------------------------
// Usage feed
// ---------------------------------------------------------------------------

async fn usage_page() -> axum::response::Response {
    Json(json!({
        "records": [],
        "nextCursor": null,
        "resumeCursor": null,
        "feedVersion": 3,
    }))
    .into_response()
}
