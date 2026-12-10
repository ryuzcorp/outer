//! The code tools: `list_files`, `read_files`, `search_code`, `commit`,
//! `history`, `show_commit`, `rollback`.

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    authed, check_build_quota, check_rev, check_storage_writable, claim_change, internal, ok,
    ok_deploy, ok_untrusted, refund_change, run_deploy, visible_app, Ctx,
};
use crate::apps::App;
use crate::git::{self, CommitError};
use crate::mcp::error::ToolError;
use crate::mcp::McpState;
use crate::ops::noreply_author;

/// One file inside a `read_files` call. Weak models send a bare path string;
/// that means the whole file. The JSON Schema stays canonical (always an
/// object) so stronger clients still learn one shape.
#[derive(Debug, JsonSchema)]
pub struct ReadFileEntry {
    /// Repo-relative path.
    pub path: String,
    /// First line to return (1-based, default 1). Not with `symbol`.
    pub start_line: Option<u64>,
    /// Last line to return, inclusive (default: end of file). Not with `symbol`.
    pub end_line: Option<u64>,
    /// A top-level function, class, const or type to return instead of a
    /// line range (`.ts/.tsx/.js/.jsx/.mjs/.cjs/.mts/.cts`, or `.astro`
    /// frontmatter). Ambiguous names are refused: use lines instead.
    pub symbol: Option<String>,
}

/// The `read_files` input: exactly one of `files` (1-20 entries to read;
/// a bad file fails inline without failing the call) or `list` (a path
/// prefix, listing the tree under it like the old `list_files`). The JSON
/// Schema stays canonical (always objects) so stronger clients still learn
/// one shape.
#[derive(Debug, JsonSchema)]
pub struct ReadFilesInput {
    /// The app slug.
    pub app: String,
    /// A commit sha (default: the tip of main).
    pub sha: Option<String>,
    /// 1-20 files to read. Exactly one of `files`, `list`.
    pub files: Option<Vec<ReadFileEntry>>,
    /// Only files under this directory. Exactly one of `files`, `list`.
    pub list: Option<String>,
}

#[derive(Debug, JsonSchema)]
pub struct SearchCodeInput {
    /// The app slug.
    pub app: String,
    /// Text to find (fixed string unless regex is true).
    pub query: String,
    /// Treat the query as an extended regular expression (text only).
    pub regex: Option<bool>,
    /// Only files matching these globs (`*`, `?`, `**`; no `/` matches the
    /// basename at any depth). At most 20.
    pub paths: Option<Vec<String>>,
    /// Surrounding lines per match, 0-5 (default 0).
    pub context: Option<u8>,
    /// Match `Query`, `QUERY` and the rest too.
    pub case_insensitive: Option<bool>,
    /// Match whole words only.
    pub word: Option<bool>,
    /// `text` (default) or `symbol`: one identifier's definitions and usages.
    pub kind: Option<String>,
    /// Search generated files too (`node_modules/`, `dist/`, lockfiles are
    /// skipped by default).
    pub include_generated: Option<bool>,
}

/// The `read_files` shapes weak models actually send, normalised into the
/// canonical input before validation: `files` strings, a `paths` alias, a
/// single `path` (plus `start_line`/`end_line`) or a single `file`.
/// Failures name the tool, the field and the expected shape.
impl<'de> Deserialize<'de> for ReadFileEntry {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(d)?;
        parse_read_entry(&value).map_err(serde::de::Error::custom)
    }
}

impl<'de> Deserialize<'de> for ReadFilesInput {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            app: Option<String>,
            sha: Option<String>,
            files: Option<Value>,
            paths: Option<Value>,
            path: Option<Value>,
            file: Option<Value>,
            start_line: Option<u64>,
            end_line: Option<u64>,
            list: Option<Value>,
        }
        let raw = Raw::deserialize(d)?;
        let app = raw.app.ok_or_else(|| {
            serde::de::Error::custom("read_files: `app` is required (the app slug)")
        })?;
        let list = match raw.list {
            None | Some(Value::Null) => None,
            Some(Value::String(prefix)) => Some(prefix),
            Some(other) => {
                return Err(serde::de::Error::custom(format!(
                    "read_files: `list` must be a path-prefix string; got {}",
                    json_kind(&other),
                )));
            }
        };
        let fileish =
            raw.files.is_some() || raw.paths.is_some() || raw.path.is_some() || raw.file.is_some();
        if list.is_some() && fileish {
            return Err(serde::de::Error::custom(
                "read_files: pass exactly one of `files` (or `paths`, `path`, `file`) and `list`",
            ));
        }
        if let Some(list) = list {
            return Ok(Self {
                app,
                sha: raw.sha,
                files: None,
                list: Some(list),
            });
        }
        let files = if let Some(files) = raw.files {
            parse_files_value(&files).map_err(serde::de::Error::custom)?
        } else if let Some(paths) = raw.paths {
            parse_string_list(&paths, "`paths`")
                .map_err(serde::de::Error::custom)?
                .into_iter()
                .map(|path| ReadFileEntry {
                    path,
                    start_line: None,
                    end_line: None,
                    symbol: None,
                })
                .collect()
        } else if let Some(single) = raw.path.as_ref().or(raw.file.as_ref()) {
            let path = single.as_str().ok_or_else(|| {
                serde::de::Error::custom(format!(
                    "read_files: `path` must be a string; got {}",
                    json_kind(single),
                ))
            })?;
            vec![ReadFileEntry {
                path: path.to_string(),
                start_line: raw.start_line,
                end_line: raw.end_line,
                symbol: None,
            }]
        } else {
            return Err(serde::de::Error::custom(
                "read_files: pass exactly one of `files` (an array of {path, start_line?, end_line?}, or `paths`, `path`, or `file`) and `list` (a path prefix)",
            ));
        };
        if files.is_empty() || files.len() > MAX_READ_FILES {
            return Err(serde::de::Error::custom(format!(
                "read_files: `files` holds 1-{MAX_READ_FILES} entries"
            )));
        }
        Ok(Self {
            app,
            sha: raw.sha,
            files: Some(files),
            list: None,
        })
    }
}

/// `search_code` takes the same string-or-array leniency for `paths` (plus
/// a `glob` alias weak models reach for). The schema stays canonical.
impl<'de> Deserialize<'de> for SearchCodeInput {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            app: Option<String>,
            query: Option<String>,
            regex: Option<bool>,
            paths: Option<Value>,
            glob: Option<Value>,
            context: Option<u8>,
            case_insensitive: Option<bool>,
            word: Option<bool>,
            kind: Option<String>,
            include_generated: Option<bool>,
        }
        let raw = Raw::deserialize(d)?;
        let app = raw.app.ok_or_else(|| {
            serde::de::Error::custom("search_code: `app` is required (the app slug)")
        })?;
        let query = raw.query.ok_or_else(|| {
            serde::de::Error::custom("search_code: `query` is required (the text to find)")
        })?;
        let mut paths = match raw.paths {
            Some(paths) => {
                parse_string_list(&paths, "`paths`").map_err(serde::de::Error::custom)?
            }
            None => Vec::new(),
        };
        if let Some(glob) = raw.glob {
            paths.extend(parse_string_list(&glob, "`glob`").map_err(serde::de::Error::custom)?);
        }
        Ok(Self {
            app,
            query,
            regex: raw.regex,
            paths: if paths.is_empty() { None } else { Some(paths) },
            context: raw.context,
            case_insensitive: raw.case_insensitive,
            word: raw.word,
            kind: raw.kind,
            include_generated: raw.include_generated,
        })
    }
}

/// The fields of one `files` entry, without the string shorthand (handled in
/// [`parse_read_entry`] so this struct never recurses).
#[derive(Deserialize)]
struct ReadFileFields {
    path: Option<String>,
    start_line: Option<u64>,
    end_line: Option<u64>,
    symbol: Option<String>,
}

/// "a string", "an array", ...: what the client sent, never the value.
fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// One `files` entry: a bare path string or the canonical object.
fn parse_read_entry(value: &Value) -> Result<ReadFileEntry, String> {
    match value {
        Value::String(path) => Ok(ReadFileEntry {
            path: path.clone(),
            start_line: None,
            end_line: None,
            symbol: None,
        }),
        Value::Object(_) => {
            let fields: ReadFileFields = serde_json::from_value(value.clone())
                .map_err(|e| format!("read_files: a `files` entry is not a file: {e}"))?;
            let path = fields
                .path
                .ok_or_else(|| "read_files: a `files` entry needs `path`".to_string())?;
            Ok(ReadFileEntry {
                path,
                start_line: fields.start_line,
                end_line: fields.end_line,
                symbol: fields.symbol,
            })
        }
        other => Err(format!(
            "read_files: `files` must be an array of {{path, start_line?, end_line?}}; got {}",
            json_kind(other),
        )),
    }
}

/// The `files` value: an array of entries (each a path string or an object)
/// or a single path string.
fn parse_files_value(value: &Value) -> Result<Vec<ReadFileEntry>, String> {
    match value {
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(i, item)| parse_read_entry(item).map_err(|e| format!("{e} (at index {i})")))
            .collect(),
        Value::String(path) => Ok(vec![ReadFileEntry {
            path: path.clone(),
            start_line: None,
            end_line: None,
            symbol: None,
        }]),
        other => Err(format!(
            "read_files: `files` must be an array of {{path, start_line?, end_line?}}; got {}",
            json_kind(other),
        )),
    }
}

/// A string-or-array-of-strings field (`paths`, `glob`).
fn parse_string_list(value: &Value, field: &str) -> Result<Vec<String>, String> {
    match value {
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                item.as_str().map(str::to_string).ok_or_else(|| {
                    format!(
                        "read_files: {field} must be an array of strings; got {} at index {i}",
                        json_kind(item),
                    )
                })
            })
            .collect(),
        Value::String(one) => Ok(vec![one.clone()]),
        other => Err(format!(
            "read_files: {field} must be an array of strings; got {}",
            json_kind(other),
        )),
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FileWriteInput {
    /// Repo-relative path.
    pub path: String,
    /// UTF-8 content (exactly one of content, base64).
    pub content: Option<String>,
    /// Raw bytes, base64-encoded (exactly one of content, base64).
    pub base64: Option<String>,
    /// Per-file CAS: the blob id read_files reported for this path. A stale
    /// blob answers conflict with the current blob; unrelated files never
    /// conflict.
    pub expect_blob: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EditInput {
    /// Repo-relative path.
    pub path: String,
    /// Exact text to replace (must occur exactly once, or set replace_all).
    pub old: String,
    /// Replacement text.
    pub new: String,
    /// Replace every occurrence instead of requiring exactly one.
    pub replace_all: Option<bool>,
    /// Per-file CAS: the blob id read_files reported. See writes.
    pub expect_blob: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LineEditInput {
    /// Repo-relative path.
    pub path: String,
    /// First line to replace (1-based, matches read_files numbering).
    pub start_line: u64,
    /// Last line to replace, inclusive.
    pub end_line: u64,
    /// Replacement text (empty deletes the lines). Line ops never change
    /// the file's trailing-newline state.
    pub new: String,
    /// Per-file CAS: the blob id read_files reported. See writes.
    pub expect_blob: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InsertInput {
    /// Repo-relative path.
    pub path: String,
    /// Line to insert after (0 is the top of the file, the line count is
    /// the end). Several inserts at one line run in input order.
    pub after_line: u64,
    /// Text to insert.
    pub insert: String,
    /// Per-file CAS: the blob id read_files reported. See writes.
    pub expect_blob: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MoveInput {
    /// Existing path.
    pub from: String,
    /// New path.
    pub to: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CommitInput {
    /// The app slug.
    pub app: String,
    /// Commit message, 1-500 chars.
    pub message: String,
    /// Expected head (CAS): a moved head answers conflict with current_sha.
    pub base: Option<String>,
    /// Full-file writes (new files or replacements).
    pub writes: Option<Vec<FileWriteInput>>,
    /// Exact-match replacements in existing files. A file with exact edits
    /// carries no line_edits or inserts in the same commit; send them as
    /// separate commits.
    pub edits: Option<Vec<EditInput>>,
    /// Line-range replacements (inclusive, 1-based read_files numbering).
    /// Ranges in one file must not overlap. Refused on a file that also
    /// carries exact edits. Copy the read_files blob into expect_blob: a
    /// shifted file then answers conflict instead of editing wrong lines.
    pub line_edits: Option<Vec<LineEditInput>>,
    /// Insertions after a line (0 is the top). Must not land inside a
    /// line_edits range of the same file, nor on a file that also carries
    /// exact edits.
    pub inserts: Option<Vec<InsertInput>>,
    /// One unified diff, or a `*** Begin Patch` block. A commit
    /// carrying patch carries no other change kind. Hunks apply with exact
    /// context; any reject fails the whole commit.
    pub patch: Option<String>,
    /// Paths to delete.
    pub deletes: Option<Vec<String>>,
    /// File renames.
    pub moves: Option<Vec<MoveInput>>,
    /// Wait for the deploy (default true). False returns immediately;
    /// poll deploy_status (with preview: true for a preview commit).
    pub wait: Option<bool>,
    /// Preview the change instead of shipping it (Pro): commits to the
    /// preview ref, deploys to the `<slug>--preview` URL with a fresh,
    /// empty data namespace, and leaves live untouched. Counts a code
    /// change like a live commit.
    pub preview: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct HistoryInput {
    /// The app slug.
    pub app: String,
    /// Only commits touching this path. Not with `sha`.
    pub path: Option<String>,
    /// Commits to skip (the next_skip cursor). Not with `sha`.
    pub skip: Option<u64>,
    /// One commit to show, with its changed files and unified patch
    /// (untrusted). Not with `path` or `skip`.
    pub sha: Option<String>,
    /// With `sha`: only these files' patch (repo-relative). The stat
    /// list still names every changed file.
    pub paths: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RollbackInput {
    /// The app slug.
    pub app: String,
    /// An earlier successfully deployed sha: the new commit copies its tree.
    pub sha: String,
    /// Wait for the deploy (default true).
    pub wait: Option<bool>,
}

/// The synced bare mirror for `slug`, or `not_found` when the app has no
/// repo yet (a brand-new app whose seed is still running).
async fn mirror(ctx: &Ctx<'_>, slug: &str) -> Result<std::path::PathBuf, ToolError> {
    crate::git::manifest::ensure_synced(&ctx.state.store, &ctx.state.git, &ctx.state.sync, slug)
        .await
        .map_err(internal)
}

/// The synced bare mirror for `slug`, shared with `add_example`.
pub(crate) async fn mirror_for(ctx: &Ctx<'_>, slug: &str) -> Result<std::path::PathBuf, ToolError> {
    mirror(ctx, slug).await
}

/// The `list` branch: the old `list_files` output, one entry per file
/// under the prefix.
async fn list_branch(
    ctx: &Ctx<'_>,
    input: &ReadFilesInput,
    prefix: &str,
) -> Result<Value, ToolError> {
    let (app, _) = visible_app(ctx, &input.app).await?;
    // Validate before the backend runs: bad shape is `invalid_argument`
    // with a message built only from agent input, so no server path can
    // leak. Anything the backend itself reports after that maps through
    // `platform_err`.
    let prefix = if prefix.is_empty() {
        None
    } else {
        Some(prefix)
    };
    if let Some(prefix) = prefix {
        crate::git::local::validate_read_path(prefix)
            .map_err(|e| ToolError::invalid_argument(e.to_string()))?;
    }
    if let Some(rev) = input.sha.as_deref() {
        check_rev("sha", rev)?;
    }
    let backend = super::backend_for(ctx, &app)?;
    let listing = backend
        .read_tree(input.sha.as_deref(), prefix, super::MCP_READ_LABEL)
        .await
        .map_err(super::platform_err)?;
    let files: Vec<Value> = listing
        .files
        .iter()
        .map(|f| json!({"path": f.path, "size": f.size}))
        .collect();
    Ok(ok(
        format!(
            "{} file(s) at {}.",
            files.len(),
            &listing.sha[..12.min(listing.sha.len())]
        ),
        json!({"sha": listing.sha, "files": files, "truncated": listing.truncated}),
    ))
}

/// Most files one `read_files` call takes.
pub const MAX_READ_FILES: usize = 20;
/// Total numbered-text bytes one `read_files` call returns; the rest is cut
/// with `truncated`, and files past the budget fail inline.
pub const MAX_READ_OUTPUT_BYTES: usize = 200 * 1024;

/// Cut `s` at `cap` bytes on a UTF-8 boundary.
fn truncate_utf8(s: &str, cap: usize) -> &str {
    let mut end = cap.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub async fn read_files(input: ReadFilesInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    if let Some(prefix) = input.list.as_deref() {
        return list_branch(ctx, &input, prefix).await;
    }
    let Some(entries) = input.files.as_ref() else {
        return Err(ToolError::invalid_argument(
            "pass exactly one of `files` and `list`",
        ));
    };
    if entries.is_empty() || entries.len() > MAX_READ_FILES {
        return Err(ToolError::invalid_argument(format!(
            "files holds 1-{MAX_READ_FILES} entries"
        )));
    }
    let (app, _) = visible_app(ctx, &input.app).await?;
    if let Some(rev) = input.sha.as_deref() {
        check_rev("sha", rev)?;
    }
    let backend = super::backend_for(ctx, &app)?;
    let head = backend
        .read_tree(input.sha.as_deref(), None, super::MCP_READ_LABEL)
        .await
        .map(|listing| listing.sha)
        .map_err(|e| match &e {
            // The tree call resolves the rev exactly like `resolve_rev`
            // did: an unknown sha is the caller's bug, and an empty repo
            // names the missing commits.
            crate::platform::PlatformError::Internal(err)
                if crate::git::local::is_unknown_rev(err) =>
            {
                ToolError::not_found("unknown commit")
            }
            crate::platform::PlatformError::Internal(err)
                if err.to_string().contains("no commits yet") =>
            {
                ToolError::not_found("app has no commits yet")
            }
            _ => super::platform_err(e),
        })?;
    let mut used = 0usize;
    let mut budget_spent = false;
    let mut truncated = false;
    let mut ok_count = 0usize;
    let mut files = Vec::with_capacity(entries.len());
    let mut data = Vec::with_capacity(entries.len());
    for entry in entries {
        if budget_spent {
            files.push(json!({
                "path": entry.path,
                "code": "invalid_argument",
                "error": "skipped: the 200 KB output budget is exhausted by earlier files",
            }));
            data.push(format!(
                "--- {}: skipped (output budget exhausted)",
                entry.path
            ));
            truncated = true;
            continue;
        }
        match read_one(&backend, &head, entry).await {
            Ok((mut file, numbered)) => {
                if used + numbered.len() > MAX_READ_OUTPUT_BYTES {
                    let room = MAX_READ_OUTPUT_BYTES.saturating_sub(used);
                    let cut = truncate_utf8(&numbered, room);
                    // A file cut to nothing is an inline skip, not an empty read.
                    if cut.is_empty() {
                        files.push(json!({
                            "path": entry.path,
                            "code": "invalid_argument",
                            "error": "skipped: the 200 KB output budget is exhausted by earlier files",
                        }));
                        data.push(format!(
                            "--- {}: skipped (output budget exhausted)",
                            entry.path
                        ));
                    } else {
                        file["text"] = json!(cut);
                        file["truncated"] = json!(true);
                        files.push(file);
                        data.push(format!(
                            "--- {}: truncated at the 200 KB output budget\n{cut}",
                            entry.path
                        ));
                        ok_count += 1;
                    }
                    used = MAX_READ_OUTPUT_BYTES;
                    budget_spent = true;
                    truncated = true;
                } else {
                    used += numbered.len();
                    file["text"] = json!(numbered);
                    files.push(file);
                    data.push(format!("--- {}\n{numbered}", entry.path));
                    ok_count += 1;
                }
            }
            Err((code, message)) => {
                files.push(json!({"path": entry.path, "code": code, "error": message}));
                data.push(format!("--- {}: {message}", entry.path));
            }
        }
    }
    let short = &head[..12.min(head.len())];
    let summary = if truncated {
        format!(
            "{ok_count} of {} file(s) at {short} (truncated).",
            files.len()
        )
    } else {
        format!("{ok_count} of {} file(s) at {short}.", files.len())
    };
    Ok(ok_untrusted(
        summary,
        data.join("\n"),
        json!({"sha": head, "files": files, "truncated": truncated}),
    ))
}

/// Map a `read_file` failure to the inline `(code, message)`: the old
/// local message-sniffs for `Internal` errors, and `platform_err`'s code
/// for everything else (a Noite 404 stays `not_found`, a 429 stays
/// `rate_limited`).
fn read_file_err(path: &str, err: crate::platform::PlatformError) -> (&'static str, String) {
    match err {
        // The old inline rules, on the local failure message: a
        // missing file is `not_found`, an over-cap or shape refusal
        // is `invalid_argument`, and anything else names the file.
        crate::platform::PlatformError::Internal(e) => {
            let msg = e.to_string();
            if msg.contains("not found") {
                ("not_found", msg)
            } else if msg.contains("over the") || msg.contains("must") || msg.contains("path") {
                ("invalid_argument", msg)
            } else {
                ("invalid_argument", format!("cannot read {path}: {msg}"))
            }
        }
        other => {
            let mapped = super::platform_err(other);
            (mapped.code, mapped.message)
        }
    }
}

/// Read one entry: `Ok` carries the structured file (without `text`) plus
/// the numbered text; `Err` carries the inline `(code, message)`.
async fn read_one(
    backend: &crate::platform::Backend,
    head: &str,
    entry: &ReadFileEntry,
) -> Result<(Value, String), (&'static str, String)> {
    if let (Some(start), Some(end)) = (entry.start_line, entry.end_line) {
        if start < 1 || end < start {
            return Err((
                "invalid_argument",
                "start_line is 1-based and end_line must not precede it".to_string(),
            ));
        }
    }
    if entry.symbol.is_some() && (entry.start_line.is_some() || entry.end_line.is_some()) {
        return Err((
            "invalid_argument",
            "symbol cannot be combined with start_line/end_line".to_string(),
        ));
    }
    if let Err(e) = crate::git::local::validate_read_path(&entry.path) {
        return Err(("invalid_argument", e.to_string()));
    }
    let content = backend
        .read_file(Some(head), &entry.path, super::MCP_READ_LABEL)
        .await
        .map_err(|e| read_file_err(&entry.path, e))?;
    // Noite cuts over-cap blobs server-side (`truncated` with empty
    // bytes); the local reader refuses them with "over the … read cap".
    // Either way the entry fails inline naming the size.
    if content.truncated {
        return Err((
            "invalid_argument",
            format!(
                "{} is {} bytes, over the {}-byte read cap",
                entry.path,
                content.size,
                crate::git::local::MAX_READ_BYTES
            ),
        ));
    }
    if content.binary || content.bytes.contains(&0) {
        return Err((
            "invalid_argument",
            format!("{} is binary ({} bytes)", entry.path, content.size),
        ));
    }
    let text = String::from_utf8(content.bytes).map_err(|e| {
        (
            "invalid_argument",
            format!("{} is not UTF-8: {e}", entry.path),
        )
    })?;
    let total = text.lines().count() as u64;
    let blob = content.blob;
    if let Some(symbol) = entry.symbol.as_deref() {
        let decl = crate::git::symbol::extract_symbol(&entry.path, &text, symbol)
            .map_err(|e| ("invalid_argument", e.to_string()))?;
        let numbered = number_lines(&text, decl.start_line, decl.end_line);
        let file = json!({
            "path": entry.path,
            "blob": blob,
            "total_lines": total,
            "start_line": decl.start_line,
            "end_line": decl.end_line,
            "symbol": symbol,
        });
        return Ok((file, numbered));
    }
    let start = entry.start_line.unwrap_or(1).max(1);
    let end = entry.end_line.unwrap_or(u64::MAX).min(total);
    let numbered = number_lines(&text, start, end);
    let file = json!({
        "path": entry.path,
        "blob": blob,
        "total_lines": total,
        "start_line": start,
        "end_line": end.min(total),
    });
    Ok((file, numbered))
}

/// Lines `start..=end` (1-based, already clamped) numbered as `N│ line`.
fn number_lines(text: &str, start: u64, end: u64) -> String {
    if end < start {
        return String::new();
    }
    text.lines()
        .enumerate()
        .skip(start.saturating_sub(1) as usize)
        .take(end.saturating_sub(start.saturating_sub(1)) as usize)
        .map(|(i, line)| format!("{}│ {line}", i + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A `word` identifier for `kind: "symbol"`: ASCII letters, digits, `_`
/// and `$`, not starting with a digit.
fn is_symbol_query(query: &str) -> bool {
    let mut chars = query.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' || c == '$' => {}
        _ => return false,
    }
    query
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

pub async fn search_code(input: SearchCodeInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    let symbol = match input.kind.as_deref() {
        None | Some("text") => false,
        Some("symbol") => true,
        Some(other) => {
            return Err(ToolError::invalid_argument(format!(
                "kind is \"text\" or \"symbol\", not {other:?}"
            )));
        }
    };
    let context = input.context.unwrap_or(0);
    if context > 5 {
        return Err(ToolError::invalid_argument("context is 0-5"));
    }
    if input.paths.as_ref().is_some_and(|p| p.len() > 20) {
        return Err(ToolError::invalid_argument("at most 20 path globs"));
    }
    if symbol {
        if input.regex.unwrap_or(false) {
            return Err(ToolError::invalid_argument(
                "regex has no effect with kind: \"symbol\"",
            ));
        }
        if !is_symbol_query(&input.query) {
            return Err(ToolError::invalid_argument(
                "kind: \"symbol\" needs one identifier (letters, digits, _ and $, not starting with a digit)",
            ));
        }
    }
    let (app, _) = visible_app(ctx, &input.app).await?;
    let backend = super::backend_for(ctx, &app)?;
    let opts = crate::platform::SearchOptions {
        regex: input.regex.unwrap_or(false) && !symbol,
        case_insensitive: input.case_insensitive.unwrap_or(false),
        word: input.word.unwrap_or(false) || symbol,
        paths: input.paths.clone().unwrap_or_default(),
        include_generated: input.include_generated.unwrap_or(false),
        context,
        limit: crate::git::local::MAX_GREP_MATCHES,
    };
    let results = backend
        .search(None, &input.query, &opts, super::MCP_READ_LABEL)
        .await
        .map_err(|e| match &e {
            // The old precedence, on the local failure message: a bad
            // query shape is the caller's bug, everything else (including
            // an empty repo) is infrastructure.
            crate::platform::PlatformError::Internal(err) => {
                let msg = err.to_string();
                if msg.contains("query")
                    || msg.contains("regex")
                    || msg.contains("context")
                    || msg.contains("glob")
                {
                    ToolError::invalid_argument(msg)
                } else {
                    internal(anyhow::anyhow!("{msg}"))
                }
            }
            _ => super::platform_err(e),
        })?;
    // Regroup the flat hits by file, in order — the shape `grep_search`
    // used to return.
    let mut files: Vec<(String, Vec<crate::platform::SearchHit>)> = Vec::new();
    for hit in results.hits {
        match files.last_mut() {
            Some((path, hits)) if *path == hit.path => hits.push(hit),
            _ => files.push((hit.path.clone(), vec![hit])),
        }
    }
    if symbol {
        return search_symbol(
            &backend,
            &results.sha,
            files,
            results.truncated,
            &input.query,
            opts.case_insensitive,
        )
        .await;
    }
    let mut structured_files = Vec::with_capacity(files.len());
    let mut data = Vec::new();
    let mut total = 0usize;
    for (path, matches) in &files {
        let mut out = Vec::with_capacity(matches.len());
        for hit in matches {
            total += 1;
            data.push(format!("{path}:{}:{}", hit.line, hit.text));
            let mut m = json!({"line": hit.line, "text": hit.text});
            if !hit.before.is_empty() {
                m["before"] = json!(hit.before);
            }
            if !hit.after.is_empty() {
                m["after"] = json!(hit.after);
            }
            out.push(m);
        }
        structured_files.push(json!({"path": path, "matches": out}));
    }
    Ok(ok_untrusted(
        format!("{total} match(es) in {} file(s).", files.len()),
        if data.is_empty() {
            "(no matches)".to_string()
        } else {
            data.join("\n")
        },
        json!({"sha": results.sha, "files": structured_files, "truncated": results.truncated}),
    ))
}
/// Split word matches into definitions (declaration lines for `query`) and
/// usages (every other match). Files the parser refuses contribute usages
/// only — an unparseable file never hides a hit. File text comes from the
/// backend (a truncated or missing blob reads as no declarations, exactly
/// like the old best-effort local read).
async fn search_symbol(
    backend: &crate::platform::Backend,
    sha: &str,
    files: Vec<(String, Vec<crate::platform::SearchHit>)>,
    truncated: bool,
    query: &str,
    case_insensitive: bool,
) -> Result<Value, ToolError> {
    let same = |name: &str| {
        if case_insensitive {
            name.eq_ignore_ascii_case(query)
        } else {
            name == query
        }
    };
    let mut structured_files = Vec::with_capacity(files.len());
    let mut data = Vec::new();
    let mut defs = 0usize;
    let mut uses = 0usize;
    for (path, matches) in &files {
        let mut decl_lines: Vec<(u64, u64)> = Vec::new();
        if let Ok(content) = backend
            .read_file(Some(sha), path, super::MCP_READ_LABEL)
            .await
        {
            if !content.truncated && !content.binary && !content.bytes.contains(&0) {
                if let Ok(text) = String::from_utf8(content.bytes) {
                    if let Ok(decls) = crate::git::symbol::top_level_decls(path, &text) {
                        decl_lines = decls
                            .iter()
                            .filter(|d| same(&d.name))
                            .map(|d| (d.start_line, d.end_line))
                            .collect();
                    }
                }
            }
        }
        let mut definitions = Vec::new();
        let mut usages = Vec::new();
        for hit in matches {
            match decl_lines.iter().find(|(start, _)| *start == hit.line) {
                Some((start, end)) => {
                    defs += 1;
                    data.push(format!("{path}:{start}:def {query}"));
                    definitions.push(json!({"line": start, "end_line": end}));
                }
                None => {
                    uses += 1;
                    data.push(format!("{path}:{}:{}", hit.line, hit.text));
                    let mut m = json!({"line": hit.line, "text": hit.text});
                    if !hit.before.is_empty() {
                        m["before"] = json!(hit.before);
                    }
                    if !hit.after.is_empty() {
                        m["after"] = json!(hit.after);
                    }
                    usages.push(m);
                }
            }
        }
        structured_files.push(json!({"path": path, "definitions": definitions, "usages": usages}));
    }
    Ok(ok_untrusted(
        format!(
            "{defs} definition(s), {uses} usage(s) in {} file(s).",
            files.len()
        ),
        if data.is_empty() {
            "(no matches)".to_string()
        } else {
            data.join("\n")
        },
        json!({"sha": sha, "files": structured_files, "truncated": truncated}),
    ))
}

fn to_commit_request(
    input: &CommitInput,
    author: git::Author,
) -> Result<git::CommitRequest, ToolError> {
    let mut writes = Vec::new();
    for w in input.writes.as_deref().unwrap_or(&[]) {
        let body = match (&w.content, &w.base64) {
            (Some(text), None) => git::WriteBody::Text(text.clone()),
            (None, Some(encoded)) => git::WriteBody::Base64(encoded.clone()),
            _ => {
                return Err(ToolError::invalid_argument(format!(
                    "write to {:?} needs exactly one of content, base64",
                    w.path
                )));
            }
        };
        writes.push(git::FileWrite {
            path: w.path.clone(),
            body,
            expect_blob: w.expect_blob.clone(),
        });
    }
    let mut edits = Vec::new();
    for e in input.edits.as_deref().unwrap_or(&[]) {
        edits.push(git::Edit {
            path: e.path.clone(),
            old: e.old.clone(),
            new: e.new.clone(),
            replace_all: e.replace_all.unwrap_or(false),
            expect_blob: e.expect_blob.clone(),
        });
    }
    let mut line_edits = Vec::new();
    for e in input.line_edits.as_deref().unwrap_or(&[]) {
        line_edits.push(git::LineEdit {
            path: e.path.clone(),
            start_line: e.start_line,
            end_line: e.end_line,
            new: e.new.clone(),
            expect_blob: e.expect_blob.clone(),
        });
    }
    let mut inserts = Vec::new();
    for i in input.inserts.as_deref().unwrap_or(&[]) {
        inserts.push(git::Insert {
            path: i.path.clone(),
            after_line: i.after_line,
            text: i.insert.clone(),
            expect_blob: i.expect_blob.clone(),
        });
    }
    Ok(git::CommitRequest {
        message: input.message.clone(),
        base: input.base.clone(),
        changes: git::CommitChanges {
            writes,
            edits,
            line_edits,
            inserts,
            patch: input.patch.clone(),
            deletes: input.deletes.clone().unwrap_or_default(),
            moves: input
                .moves
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(|m| git::Move {
                    from: m.from.clone(),
                    to: m.to.clone(),
                })
                .collect(),
        },
        author,
    })
}

pub async fn commit(input: CommitInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    if input.preview.unwrap_or(false) {
        return commit_preview_routed(input, ctx).await;
    }
    let (app, _) = visible_app(ctx, &input.app).await?;
    let caller = authed(ctx)?;
    let author = noreply_author(&caller.account_id, &caller.email, &ctx.state.domain);
    let request = to_commit_request(&input, author)?;
    if let Some(base) = input.base.as_deref() {
        check_rev("base", base)?;
    }
    // Claimed before the git work: a commit that never happens (bad base,
    // moved head) gives the change back; a created commit counts even when
    // its deploy fails or is blocked.
    // A refused build spends nothing: the build-minutes check runs before
    // the change claim, so a capped account keeps its code changes.
    // Charged to the app owner whoever calls (spec §3): a collaborator's
    // commit counts against the owner's daily changes.
    check_build_quota(&ctx.state.pool, &ctx.state.plans_url(), &app.owner_id).await?;
    check_storage_writable(&ctx.state.pool, &ctx.state.plans_url(), &app).await?;
    // A handoff refuses before the claim, so a retry costs no quota.
    super::check_no_drain(ctx.state)?;
    let claim = claim_change(&ctx.state.pool, &ctx.state.plans_url(), &app.owner_id).await?;
    let backend = super::backend_for(ctx, &app)?;
    if let crate::platform::Backend::Noite(noite, project) = &backend {
        return noite_commit(ctx, &app, &backend, noite, project, input, request, claim).await;
    }
    // Admission comes before the first ref/WAL effect and covers the whole
    // git work. A fence either denies it here (the claim is refunded) or
    // drains after this clone is dropped, before the deploy's own lease.
    let admitted = match ctx
        .state
        .sync
        .admit(&ctx.state.pool, &app.id, "commit")
        .await
    {
        Ok(admitted) => admitted,
        Err(denied) => {
            if let Err(refund) = refund_change(&ctx.state.pool, &app.owner_id).await {
                tracing::warn!("commit refund failed: {refund:#}");
            }
            return Err(super::source_refusal(denied));
        }
    };
    let outcome = match git::commit::commit_with_outcome(
        &ctx.state.store,
        &ctx.state.git,
        &admitted,
        &app.slug,
        request,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(e) => {
            if let Err(refund) = refund_change(&ctx.state.pool, &app.owner_id).await {
                tracing::warn!("commit refund failed: {refund:#}");
            }
            return Err(ToolError::from_commit(e));
        }
    };
    drop(admitted);
    let sha = outcome.sha;
    let deploy = run_deploy(ctx.state, &app, &sha, input.wait.unwrap_or(true)).await?;
    // Quota threshold emails (alerts #2), off the critical path.
    super::spawn_quota_email(ctx.state, &app.owner_id, claim.used, claim.limit);
    let quota =
        json!({"limit": claim.limit, "used": claim.used, "resets_at": super::resets_at_utc()});
    let mut summary = format!(
        "Committed {} ({}).",
        &sha[..12.min(sha.len())],
        deploy["status"].as_str().unwrap_or("")
    );
    if !outcome.formatted.is_empty() {
        summary.push_str(&format!(" Formatted {} file(s).", outcome.formatted.len()));
    }
    let mut commit = json!({"sha": sha, "formatted": outcome.formatted});
    if !outcome.format_skipped.is_empty() {
        commit["format_skipped"] = json!(outcome
            .format_skipped
            .iter()
            .map(|s| json!({"path": s.path, "reason": s.reason}))
            .collect::<Vec<_>>());
    }
    let structured = json!({"commit": commit, "deploy": deploy, "quota": quota});
    Ok(ok_deploy(
        summary,
        &structured["deploy"].clone(),
        structured,
    ))
}

/// `commit {preview: true}` routes by backend: native keeps the fleet
/// reservation flow, Noite commits to an ephemeral draft and builds it as
/// a preview target. The Pro gate and quota apply on both.
async fn commit_preview_routed(input: CommitInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    let (app, _) = visible_app(ctx, &input.app).await?;
    if !matches!(
        super::backend_for(ctx, &app)?,
        crate::platform::Backend::Noite(..)
    ) {
        return commit_to_preview(input, ctx).await;
    }
    super::preview::require_pro(ctx, &app.owner_id, &app.slug, "preview deploys", "are").await?;
    let caller = authed(ctx)?;
    let author = noreply_author(&caller.account_id, &caller.email, &ctx.state.domain);
    let request = to_commit_request(&input, author)?;
    if let Some(base) = input.base.as_deref() {
        check_rev("base", base)?;
    }
    check_build_quota(&ctx.state.pool, &ctx.state.plans_url(), &app.owner_id).await?;
    check_storage_writable(&ctx.state.pool, &ctx.state.plans_url(), &app).await?;
    super::check_no_drain(ctx.state)?;
    let claim = claim_change(&ctx.state.pool, &ctx.state.plans_url(), &app.owner_id).await?;
    let backend = super::backend_for(ctx, &app)?;
    let crate::platform::Backend::Noite(noite, project) = &backend else {
        return Err(crate::mcp::error::ToolError::internal(
            "backend switched under this preview commit; retry",
        ));
    };
    noite_commit_preview(
        ctx,
        &app,
        &backend,
        noite,
        project,
        input.wait,
        request,
        claim,
        std::time::Instant::now(),
    )
    .await
}

/// The `commit` path for Noite apps: the same guards and quota as the
/// native path above, then the materialized commit through the commits API
/// and the deploy through the deployments API, polled like an awaited
/// native deploy. Output keys match the native answer; only the deploy
/// runs on Noite (no content gate yet — the publish-gate hook lands in
/// slice 8 — and no local formatter pass).
#[allow(clippy::too_many_arguments)]
async fn noite_commit(
    ctx: &Ctx<'_>,
    app: &App,
    backend: &crate::platform::Backend,
    noite: &crate::platform::NoitePlatform,
    project: &crate::platform::ProjectRef,
    input: CommitInput,
    request: git::CommitRequest,
    claim: super::Claim,
) -> Result<Value, ToolError> {
    use super::{MovedHint, MCP_COMMIT_LABEL};
    let started = std::time::Instant::now();
    let wait = input.wait.unwrap_or(true);
    if input.preview.unwrap_or(false) {
        return noite_commit_preview(
            ctx, app, backend, noite, project, input.wait, request, claim, started,
        )
        .await;
    }
    let fingerprint = format!("{:?}", request.changes);
    let key = super::write_key_for(
        "commit",
        &[
            &app.id,
            &request.author.email,
            &request.message,
            request.base.as_deref().unwrap_or(""),
            &fingerprint,
        ],
    );
    let req = crate::platform::PendingCommit {
        message: request.message,
        base: request.base,
        author_name: request.author.name,
        author_email: request.author.email,
        changes: request.changes,
        idempotency_key: key,
    };
    let outcome = match backend.commit_direct(req, MCP_COMMIT_LABEL).await {
        Ok(outcome) => outcome,
        Err(err) => {
            if let Err(refund) = refund_change(&ctx.state.pool, &app.owner_id).await {
                tracing::warn!("commit refund failed: {refund:#}");
            }
            return Err(super::platform_write_err(
                backend,
                MCP_COMMIT_LABEL,
                err,
                MovedHint::Commit,
            )
            .await);
        }
    };
    let sha = outcome.sha.clone();
    let deploy_key = super::write_key_for("deploy", &[&app.id, &sha]);
    // Publishing `main` already deploys the moved tip on Noite; joining
    // that attempt is what keeps one production deployment per commit.
    let info = match noite
        .ensure_production_deploy(project, &sha, &deploy_key, MCP_COMMIT_LABEL)
        .await
    {
        Ok(info) => info,
        Err(err) => {
            // The commit exists, so the change counts even though no deploy
            // runs: report the mapping error, like a blocked native deploy.
            return Err(super::platform_write_err(
                backend,
                MCP_COMMIT_LABEL,
                err,
                MovedHint::Commit,
            )
            .await);
        }
    };
    let deploy = if wait {
        let info = super::poll_noite_deploy(
            noite,
            project,
            &info.deploy_id,
            ctx.state.tool_wait,
            MCP_COMMIT_LABEL,
        )
        .await?;
        let log = if info.status == "failed" {
            Some(
                backend
                    .deployment_log(&info.deploy_id, false, MCP_COMMIT_LABEL)
                    .await
                    .map_err(super::platform_err)?,
            )
        } else {
            None
        };
        super::noite_deploy_value(
            Some(ctx.state.app_url(&app.slug)),
            &info,
            log.as_deref(),
            started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        )
    } else {
        json!({
            "status": "building",
            "sha": sha,
            "next": "call deploy_status with wait: true",
        })
    };
    super::spawn_quota_email(ctx.state, &app.owner_id, claim.used, claim.limit);
    let quota =
        json!({"limit": claim.limit, "used": claim.used, "resets_at": super::resets_at_utc()});
    let mut summary = format!(
        "Committed {} ({}).",
        &sha[..12.min(sha.len())],
        deploy["status"].as_str().unwrap_or("")
    );
    if !outcome.formatted.is_empty() {
        summary.push_str(&format!(" Formatted {} file(s).", outcome.formatted.len()));
    }
    let mut commit = json!({"sha": sha, "formatted": outcome.formatted});
    if !outcome.format_skipped.is_empty() {
        commit["format_skipped"] = json!(outcome
            .format_skipped
            .iter()
            .map(|s| json!({"path": s.path, "reason": s.reason}))
            .collect::<Vec<_>>());
    }
    let structured = json!({"commit": commit, "deploy": deploy, "quota": quota});
    Ok(ok_deploy(
        summary,
        &structured["deploy"].clone(),
        structured,
    ))
}

/// The `commit {preview: true}` path for Noite apps: the ops land on an
/// ephemeral draft ref and the preview target builds the draft tip. No
/// ports, no fleet rows, no local draft table.
#[allow(clippy::too_many_arguments)]
async fn noite_commit_preview(
    ctx: &Ctx<'_>,
    app: &App,
    backend: &crate::platform::Backend,
    noite: &crate::platform::NoitePlatform,
    project: &crate::platform::ProjectRef,
    wait: Option<bool>,
    request: git::CommitRequest,
    claim: super::Claim,
    started: std::time::Instant,
) -> Result<Value, ToolError> {
    use super::{MovedHint, MCP_COMMIT_LABEL};
    let wait = wait.unwrap_or(true);
    let caller = super::authed(ctx)?;
    // One stable preview ref per (app, account): Noite mints one preview
    // environment per `source_ref`, so reusing the ref keeps the cap at one
    // instead of leaking a new environment per call. The commit advances
    // that ref with a CAS on its exact tip.
    let draft = crate::platform::NoitePlatform::preview_draft_id_for(&app.id, &caller.account_id);
    let tip = noite
        .draft_tip(project, &draft, MCP_COMMIT_LABEL)
        .await
        .map_err(super::platform_err)?;
    let fingerprint = format!("{:?}", request.changes);
    let key = super::write_key_for(
        "preview",
        &[
            &app.id,
            &caller.account_id,
            &request.message,
            request.base.as_deref().unwrap_or(""),
            tip.as_deref().unwrap_or(""),
            &fingerprint,
        ],
    );
    let req = crate::platform::PendingCommit {
        message: request.message,
        base: request.base.clone(),
        author_name: request.author.name,
        author_email: request.author.email,
        changes: request.changes,
        idempotency_key: key,
    };
    let outcome = match noite
        .commit_draft(
            project,
            &draft,
            &req,
            req.base.as_deref(),
            tip.as_deref(),
            MCP_COMMIT_LABEL,
        )
        .await
    {
        Ok(outcome) => outcome,
        Err(err) => {
            if let Err(refund) = refund_change(&ctx.state.pool, &app.owner_id).await {
                tracing::warn!("commit refund failed: {refund:#}");
            }
            return Err(super::platform_write_err(
                backend,
                MCP_COMMIT_LABEL,
                err,
                MovedHint::Commit,
            )
            .await);
        }
    };
    let sha = outcome.sha;
    let launch = match noite
        .preview_create(project, &format!("refs/drafts/{draft}"), MCP_COMMIT_LABEL)
        .await
    {
        Ok(launch) => launch,
        Err(err) => {
            return Err(super::platform_write_err(
                backend,
                MCP_COMMIT_LABEL,
                err,
                MovedHint::Commit,
            )
            .await);
        }
    };
    let deploy = if wait {
        let info = super::poll_noite_deploy(
            noite,
            project,
            &launch.deploy_id,
            ctx.state.tool_wait,
            MCP_COMMIT_LABEL,
        )
        .await?;
        let log = if info.status == "failed" {
            Some(
                backend
                    .deployment_log(&info.deploy_id, false, MCP_COMMIT_LABEL)
                    .await
                    .map_err(super::platform_err)?,
            )
        } else {
            None
        };
        super::noite_deploy_value(
            Some(launch.url.clone()),
            &info,
            log.as_deref(),
            started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        )
    } else {
        json!({
            "status": "building",
            "sha": sha,
            "next": "call deploy_status with wait: true",
        })
    };
    super::spawn_quota_email(ctx.state, &app.owner_id, claim.used, claim.limit);
    let quota =
        json!({"limit": claim.limit, "used": claim.used, "resets_at": super::resets_at_utc()});
    let summary = format!(
        "Committed {} to preview ({}).",
        &sha[..12.min(sha.len())],
        deploy["status"].as_str().unwrap_or("")
    );
    let structured = json!({
        "commit": {"sha": sha},
        "deploy": deploy,
        "quota": quota,
        "preview_url": launch.url,
    });
    Ok(ok_deploy(
        summary,
        &structured["deploy"].clone(),
        structured,
    ))
}

/// The `commit {preview: true}` path: the Pro gate, a host-cap fast check
/// and the change claim all run BEFORE the git work (a refused preview burns
/// no quota and writes nothing). The commit lands on the preview ref, the
/// row names the fleet (reusing ports across refreshes of one preview
/// lifetime; the cap is enforced again with the port reservation, rolling
/// the git work back when a rival filled the last slot), and the deploy runs
/// under the preview identity with a fresh data namespace. A failed deploy
/// still counts the change, exactly like a live commit.
async fn commit_to_preview(input: CommitInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    let (app, _) = visible_app(ctx, &input.app).await?;
    super::preview::require_pro(ctx, &app.owner_id, &app.slug, "preview deploys", "are").await?;
    let caller = authed(ctx)?;
    let author = noreply_author(&caller.account_id, &caller.email, &ctx.state.domain);
    let request = to_commit_request(&input, author)?;
    if let Some(base) = input.base.as_deref() {
        check_rev("base", base)?;
    }
    // One preview per app; the host cap bounds total preview fleets. A
    // refresh of the existing preview needs no new slot.
    if crate::preview::preview_of(&app).is_none() {
        let max = ctx.state.fleets.preview_max();
        let used = crate::preview::count_previews(&ctx.state.pool)
            .await
            .map_err(internal)?;
        if used >= max as u64 {
            let retry_after_s = crate::preview::oldest_preview_touch(&ctx.state.pool)
                .await
                .map_err(internal)?
                .map(|oldest| {
                    (oldest + crate::preview::PREVIEW_IDLE_TTL_MS - crate::apps::now_ms()).max(1)
                        as u64
                })
                .unwrap_or(60);
            return Err(ToolError::rate_limited(
                format!("preview capacity is full ({used}/{max} active previews)"),
                retry_after_s,
            ));
        }
    }
    check_build_quota(&ctx.state.pool, &ctx.state.plans_url(), &app.owner_id).await?;
    check_storage_writable(&ctx.state.pool, &ctx.state.plans_url(), &app).await?;
    // A handoff refuses before the claim, so a retry costs no quota.
    super::check_no_drain(ctx.state)?;
    let claim = claim_change(&ctx.state.pool, &ctx.state.plans_url(), &app.owner_id).await?;
    // One admission covers the preview publish and its cap/port rollback:
    // the rollback below must not take a second lease after this mutation
    // was admitted.
    let admitted = match ctx
        .state
        .sync
        .admit(&ctx.state.pool, &app.id, "commit-preview")
        .await
    {
        Ok(admitted) => admitted,
        Err(denied) => {
            if let Err(refund) = refund_change(&ctx.state.pool, &app.owner_id).await {
                tracing::warn!("commit refund failed: {refund:#}");
            }
            return Err(super::source_refusal(denied));
        }
    };
    let outcome = match git::commit::commit_preview(
        &ctx.state.store,
        &ctx.state.git,
        &admitted,
        &app.slug,
        request,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(e) => {
            if let Err(refund) = refund_change(&ctx.state.pool, &app.owner_id).await {
                tracing::warn!("commit refund failed: {refund:#}");
            }
            return Err(ToolError::from_commit(e));
        }
    };
    let sha = outcome.sha;
    // Ports are claimed once per preview lifetime and reused across
    // refreshes, so a running preview fleet's ports never churn under it.
    // The reservation runs after the commit (the sha is an input) under one
    // lock: the second of two racing first-time commits already sees the
    // first's ports, and a cap filled in between rolls the git work back.
    let (port, internal_port) = match crate::preview::preview_of(&app) {
        Some(existing) => (existing.port, existing.internal_port),
        None => {
            let max = ctx.state.fleets.preview_max();
            match crate::apps::claim_preview_ports(&ctx.state.pool, &ctx.state.alloc, &app.id, max)
                .await
            {
                Ok(ports) => ports,
                Err(e) if e.is::<crate::apps::PreviewCapFull>() => {
                    // A rival preview took the last slot after the
                    // pre-commit check: drop the just-published ref (it
                    // names no row) and refuse without burning quota.
                    let _ = crate::git::manifest::clear_preview(
                        &ctx.state.store,
                        &ctx.state.git,
                        &admitted,
                        &app.slug,
                    )
                    .await;
                    if let Err(refund) = refund_change(&ctx.state.pool, &app.owner_id).await {
                        tracing::warn!("commit refund failed: {refund:#}");
                    }
                    let retry_after_s = crate::preview::oldest_preview_touch(&ctx.state.pool)
                        .await
                        .map_err(internal)?
                        .map(|oldest| {
                            (oldest + crate::preview::PREVIEW_IDLE_TTL_MS - crate::apps::now_ms())
                                .max(1) as u64
                        })
                        .unwrap_or(60);
                    return Err(ToolError::rate_limited(e.to_string(), retry_after_s));
                }
                Err(e) if e.is::<crate::apps::CreateError>() => {
                    // The fleet-port range filled between the commit and the
                    // reservation: same rollback as a filled preview cap, but
                    // the platform is out of ports, so this refuses with the
                    // retryable `capacity` error instead of `rate_limited`.
                    let _ = crate::git::manifest::clear_preview(
                        &ctx.state.store,
                        &ctx.state.git,
                        &admitted,
                        &app.slug,
                    )
                    .await;
                    if let Err(refund) = refund_change(&ctx.state.pool, &app.owner_id).await {
                        tracing::warn!("commit refund failed: {refund:#}");
                    }
                    let capacity = e.downcast::<crate::apps::CreateError>().map_err(internal)?;
                    return Err(ToolError::from_create(
                        capacity,
                        "pro",
                        &ctx.state.plans_url(),
                    ));
                }
                Err(e) => return Err(internal(e)),
            }
        }
    };
    // The source mutation (publish, or its rollback) is over; the preview
    // deploy takes its own lease from the pipeline.
    drop(admitted);
    let now = crate::apps::now_ms();
    crate::preview::set_preview(&ctx.state.pool, &app.id, &sha, now, port, internal_port)
        .await
        .map_err(internal)?;
    // Re-read: the deploy runs under the preview identity, which lives in
    // the row this just wrote — the `app` above predates it.
    let app = crate::apps::get_by_id(&ctx.state.pool, &app.id)
        .await
        .map_err(internal)?
        .ok_or_else(|| internal(anyhow::anyhow!("app {} vanished mid-commit", app.slug)))?;
    let deploy =
        super::run_preview_deploy(ctx.state, &app, &sha, input.wait.unwrap_or(true)).await?;
    super::spawn_quota_email(ctx.state, &app.owner_id, claim.used, claim.limit);
    let quota =
        json!({"limit": claim.limit, "used": claim.used, "resets_at": super::resets_at_utc()});
    let preview_url = crate::preview::preview_url(
        &ctx.state.app_scheme,
        &app.slug,
        &ctx.state.apps_domain,
        &ctx.state.app_port_suffix,
    );
    let mut summary = format!(
        "Committed {} to the preview ({}). Live is untouched; try it at {}.",
        &sha[..12.min(sha.len())],
        deploy["status"].as_str().unwrap_or(""),
        preview_url,
    );
    if !outcome.formatted.is_empty() {
        summary.push_str(&format!(" Formatted {} file(s).", outcome.formatted.len()));
    }
    let mut commit = json!({"sha": sha, "formatted": outcome.formatted});
    if !outcome.format_skipped.is_empty() {
        commit["format_skipped"] = json!(outcome
            .format_skipped
            .iter()
            .map(|s| json!({"path": s.path, "reason": s.reason}))
            .collect::<Vec<_>>());
    }
    let structured = json!({
        "commit": commit,
        "deploy": deploy,
        "quota": quota,
        "preview_url": preview_url,
    });
    Ok(ok_deploy(
        summary,
        &structured["deploy"].clone(),
        structured,
    ))
}

pub async fn history(input: HistoryInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    if let Some(sha) = input.sha.as_deref() {
        if input.path.is_some() {
            return Err(ToolError::invalid_argument(
                "history: `sha` shows one commit; `path` lists commits touching a path. Pass one or the other.",
            ));
        }
        if input.skip.is_some_and(|skip| skip > 0) {
            return Err(ToolError::invalid_argument(
                "history: `sha` shows one commit; `skip` pages the commit list. Pass one or the other.",
            ));
        }
        return show_commit_data(ctx, &input.app, sha, input.paths.unwrap_or_default()).await;
    }
    if input.paths.is_some() {
        return Err(ToolError::invalid_argument(
            "history: `paths` filters one commit's patch; pass `sha` with it, or use `path` to list commits touching a path.",
        ));
    }
    let (app, _) = visible_app(ctx, &input.app).await?;
    if let Some(path) = input.path.as_deref() {
        crate::git::local::validate_read_path(path)
            .map_err(|e| ToolError::invalid_argument(e.to_string()))?;
    }
    let backend = super::backend_for(ctx, &app)?;
    let skip = input.skip.unwrap_or(0) as usize;
    let page = match backend
        .history(None, input.path.as_deref(), skip, 50, super::MCP_READ_LABEL)
        .await
    {
        Ok(page) => page,
        // An empty hosted repo 404s ("no commits yet"); the list branch
        // answers `(no commits)` instead, like native.
        Err(crate::platform::PlatformError::Api {
            status: 404,
            message,
        }) if message.contains("no commits yet") => {
            return empty_history();
        }
        Err(e) => return Err(super::platform_err(e)),
    };
    let commits: Vec<Value> = page
        .commits
        .iter()
        .map(|e| {
            json!({
                "sha": e.sha,
                "author": e.author_name,
                "email": e.author_email,
                "at": e.at,
                "message": e.message,
            })
        })
        .collect();
    // The list is framed like the `sha` branch: author names and messages
    // travel with the notice, since the tool is advertised untrusted.
    let data = page
        .commits
        .iter()
        .map(|e| format!("{} {}: {}", e.sha, e.author_name, e.message))
        .collect::<Vec<_>>()
        .join("\n");
    Ok(ok_untrusted(
        format!("{} commit(s).", commits.len()),
        if data.is_empty() {
            "(no commits)".to_string()
        } else {
            data
        },
        json!({"head": page.head, "commits": commits, "next_skip": page.next_skip}),
    ))
}

/// The empty history page: no commits yet.
fn empty_history() -> Result<Value, ToolError> {
    Ok(ok_untrusted(
        "0 commit(s).",
        "(no commits)".to_string(),
        json!({"head": Value::Null, "commits": [], "next_skip": 0}),
    ))
}

/// Most patch bytes one `show_commit` call returns: a root commit's whole
/// tree would otherwise eat the model's context. The per-file stat list is
/// never cut, so the call still names every file.
pub const MAX_SHOW_PATCH_BYTES: usize = 20 * 1024;

/// The `sha` branch: one commit's metadata, changed files and unified
/// patch (untrusted).
async fn show_commit_data(
    ctx: &Ctx<'_>,
    slug: &str,
    sha: &str,
    paths: Vec<String>,
) -> Result<Value, ToolError> {
    let (app, _) = visible_app(ctx, slug).await?;
    check_rev("sha", sha)?;
    for path in &paths {
        crate::git::local::validate_read_path(path)
            .map_err(|e| ToolError::invalid_argument(e.to_string()))?;
    }
    let backend = super::backend_for(ctx, &app)?;
    let detail = backend
        .commit_detail(sha, &paths, super::MCP_READ_LABEL)
        .await
        .map_err(|e| match &e {
            crate::platform::PlatformError::Internal(err)
                if err.to_string().contains("unknown commit") =>
            {
                ToolError::not_found(err.to_string())
            }
            _ => super::platform_err(e),
        })?;
    // Native narrows the patch to `paths` in git; the Noite commit endpoint
    // has no such filter, so narrow client-side there only. Path narrowing
    // is selection, never truncation: `truncated` answers only the backend
    // flag and the byte-budget cut below.
    let (patch, cut) = select_patch(
        &detail.patch,
        &paths,
        matches!(backend, crate::platform::Backend::Noite(..)),
    );
    let truncated = detail.truncated || cut;
    let mut stat_lines = Vec::with_capacity(detail.files.len());
    let mut files = Vec::with_capacity(detail.files.len());
    for stat in &detail.files {
        let status = stat.status.to_string();
        stat_lines.push(if stat.binary {
            format!("{status} {} binary", stat.path)
        } else {
            format!("{} {} +{}/-{}", status, stat.path, stat.added, stat.removed)
        });
        files.push(json!({
            "path": stat.path,
            "status": status,
            "added": stat.added,
            "removed": stat.removed,
        }));
    }
    let mut summary = format!(
        "{} ({} file(s)).\n{}",
        &detail.commit.sha[..12.min(detail.commit.sha.len())],
        files.len(),
        stat_lines.join("\n"),
    );
    if truncated {
        summary.push_str(
            "\nPatch cut at 20 KB. To see files, call open_app for the tree, or read_files {paths} for contents.",
        );
    } else if detail.root {
        summary.push_str(
            "\nRoot commit: the patch is the whole tree. To see files, call open_app for the tree, or read_files {paths} for contents.",
        );
    }
    let structured = json!({
        "commit": {
            "sha": detail.commit.sha,
            "author": detail.commit.author_name,
            "email": detail.commit.author_email,
            "at": detail.commit.at,
            "message": detail.commit.message,
        },
        "files": files,
        // The patch rides in the text block only (like `read_files`):
        // duplicating it here doubled every response.
        "truncated": truncated,
        "root": detail.root,
    });
    Ok(ok_untrusted(summary, patch.to_string(), structured))
}

/// Narrow `patch` to `paths` (for backends without server-side filtering)
/// and cap it at the output budget: the shown patch and whether the
/// budget cut it. Narrowing is selection, never truncation — a small
/// patch filtered to one file is complete, not cut.
fn select_patch(patch: &str, paths: &[String], filter: bool) -> (String, bool) {
    let filtered = if filter {
        filter_patch(patch, paths)
    } else {
        patch.to_string()
    };
    // The read_files budget helper, on the patch only: stats are never cut.
    let shown = truncate_utf8(&filtered, MAX_SHOW_PATCH_BYTES);
    let cut = shown.len() < filtered.len();
    (shown.to_string(), cut)
}

/// Keep only the `diff --git` sections of `patch` that touch `paths`.
/// `paths` is empty in the common case and the patch passes through
/// untouched. A selector matches a file exactly or names a directory it
/// lives under (`src` keeps `src/a.ts`), against either side of the
/// header (a rename keeps the section when either name matches).
/// Sections whose header does not parse stay in — never hide data the
/// caller cannot otherwise see.
fn filter_patch(patch: &str, paths: &[String]) -> String {
    if paths.is_empty() {
        return patch.to_string();
    }
    let mut kept = String::new();
    let mut current: Option<(String, String)> = None;
    let mut buf = String::new();
    let flush = |current: &mut Option<(String, String)>, buf: &mut String, kept: &mut String| {
        match current.take() {
            // A section whose header parsed: keep it only on a match.
            Some((a, b)) if paths.iter().any(|f| path_hit(f, &a) || path_hit(f, &b)) => {
                kept.push_str(buf)
            }
            Some(_) => {}
            // Preamble before the first section: keep it.
            None if !buf.is_empty() => kept.push_str(buf),
            None => {}
        }
        buf.clear();
    };
    for line in patch.split_inclusive('\n') {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            flush(&mut current, &mut buf, &mut kept);
            match split_diff_git(rest) {
                Some(names) => {
                    current = Some(names);
                    buf.push_str(line);
                }
                // Unparseable header: keep the section verbatim, never
                // hide data behind a parse failure.
                None => kept.push_str(line),
            }
            continue;
        }
        buf.push_str(line);
    }
    flush(&mut current, &mut buf, &mut kept);
    kept
}

/// A `paths` selector hits a section file exactly or by directory: `src`
/// keeps `src/a.ts`, while a bare prefix (`sr`) matches nothing. A
/// trailing slash on the selector is tolerated.
fn path_hit(selector: &str, path: &str) -> bool {
    let selector = selector.strip_suffix('/').unwrap_or(selector);
    path == selector || path.starts_with(&format!("{selector}/"))
}

/// Split a `diff --git` header tail into its `(a-side, b-side)` paths,
/// without their `a/`/`b/` prefixes. Handles C-quoted names (git quotes
/// non-ASCII bytes by default) and unquoted names containing spaces;
/// anything else is `None` so the caller keeps the section.
fn split_diff_git(rest: &str) -> Option<(String, String)> {
    let rest = rest.trim_end();
    if let Some(quoted) = rest.strip_prefix('"') {
        let (a, after) = unquote_c(quoted)?;
        let after = after.strip_prefix(' ')?;
        let (b, tail) = unquote_c(after.strip_prefix('"')?)?;
        if !tail.trim().is_empty() {
            return None;
        }
        return Some((
            a.strip_prefix("a/")?.to_string(),
            b.strip_prefix("b/")?.to_string(),
        ));
    }
    // Unquoted: `a/<path> b/<path>`. Paths may contain spaces, so every
    // ` b/` boundary is a candidate split: prefer the one whose sides
    // agree (both sides name the same file outside renames), else the
    // single candidate, else give up and keep the section.
    let mut candidates = Vec::new();
    let mut from = 0;
    while let Some(i) = rest[from..].find(" b/") {
        let i = from + i;
        let (left, right) = rest.split_at(i);
        let right = &right[1..]; // drop the joining space
        if let (Some(a), Some(b)) = (left.strip_prefix("a/"), right.strip_prefix("b/")) {
            candidates.push((a.to_string(), b.to_string()));
        }
        from = i + 1;
    }
    if candidates.iter().any(|(a, b)| a == b) {
        candidates.into_iter().find(|(a, b)| a == b)
    } else if candidates.len() == 1 {
        candidates.into_iter().next()
    } else {
        None
    }
}

/// Parse one C-quoted git name (the text after the opening `"`): the name
/// and the text after the closing quote. Git emits `\\`, `\"`, `\n`,
/// `\t`, `\r`, `\a`, `\b`, `\f`, `\v` and `\ooo` octal escapes; anything
/// else (or a missing close quote, or non-UTF-8 bytes) is `None`.
fn unquote_c(s: &str) -> Option<(String, &str)> {
    let mut bytes: Vec<u8> = Vec::new();
    let mut chars = s.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Some((String::from_utf8(bytes).ok()?, &s[i + 1..])),
            '\\' => {
                let (_, e) = chars.next()?;
                match e {
                    'n' => bytes.push(b'\n'),
                    't' => bytes.push(b'\t'),
                    'r' => bytes.push(b'\r'),
                    'a' => bytes.push(0x07),
                    'b' => bytes.push(0x08),
                    'f' => bytes.push(0x0c),
                    'v' => bytes.push(0x0b),
                    '\\' => bytes.push(b'\\'),
                    '"' => bytes.push(b'"'),
                    '0'..='7' => {
                        let mut val = e.to_digit(8)?;
                        for _ in 0..2 {
                            let mut peek = chars.clone();
                            match peek.next() {
                                Some((_, d @ '0'..='7')) => {
                                    chars = peek;
                                    val = val * 8 + d.to_digit(8)?;
                                }
                                _ => break,
                            }
                        }
                        bytes.push(u8::try_from(val).ok()?);
                    }
                    _ => return None,
                }
            }
            _ => {
                let mut buf = [0u8; 4];
                bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
    None
}

pub async fn rollback(input: RollbackInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    let (app, _) = visible_app(ctx, &input.app).await?;
    let caller = authed(ctx)?;
    rollback_to(
        ctx.state,
        &app,
        &caller.account_id,
        &caller.email,
        &input.sha,
        input.wait.unwrap_or(true),
    )
    .await
}

/// The `rollback_to` path for Noite apps: the target must be a successfully
/// deployed commit (matched by sha prefix over the recent hundred
/// attempts), and the server pins the rejected tip and drives the restore
/// through the deploy path itself. Output keys match the native answer;
/// rollbacks never count as code changes on either backend.
#[allow(clippy::too_many_arguments)]
async fn noite_rollback_to(
    state: &McpState,
    app: &App,
    backend: &crate::platform::Backend,
    noite: &crate::platform::NoitePlatform,
    project: &crate::platform::ProjectRef,
    account_id: &str,
    email: &str,
    sha: &str,
    wait: bool,
) -> Result<Value, ToolError> {
    use super::{MovedHint, MCP_ROLLBACK_LABEL};
    let started = std::time::Instant::now();
    // Coalesce: a deploy already queued or running for this app wins over
    // a new rollback. Report it (awaited or not) instead of building.
    if let Some(info) = noite
        .latest_deployment_for(project, false, MCP_ROLLBACK_LABEL)
        .await
        .map_err(super::platform_err)?
    {
        if !crate::platform::is_terminal_deploy_status(&info.status) {
            let deploy = if wait {
                let settled = super::poll_noite_deploy(
                    noite,
                    project,
                    &info.deploy_id,
                    state.tool_wait,
                    MCP_ROLLBACK_LABEL,
                )
                .await?;
                if crate::platform::is_terminal_deploy_status(&settled.status) {
                    super::noite_deploy_value(
                        Some(state.app_url(&app.slug)),
                        &settled,
                        None,
                        started.elapsed().as_millis().min(u64::MAX as u128) as u64,
                    )
                } else {
                    json!({
                        "status": settled.status,
                        "deploy_id": settled.deploy_id,
                        "sha": settled.sha,
                        "next": "call deploy_status with wait: true",
                    })
                }
            } else {
                json!({
                    "status": info.status,
                    "deploy_id": info.deploy_id,
                    "sha": info.sha,
                    "next": "call deploy_status with wait: true",
                })
            };
            let structured = json!({"commit": {"sha": info.sha}, "deploy": deploy});
            let summary = format!(
                "A deploy is already running; reporting it instead of a new rollback ({}).",
                structured["deploy"]["status"].as_str().unwrap_or("")
            );
            return Ok(super::ok_deploy(
                summary,
                &structured["deploy"].clone(),
                structured,
            ));
        }
    }
    // The target must be a successfully deployed commit: its tree is known
    // good. Agents quote short shas from `history`: a prefix names the
    // target when it matches exactly one successful deploy in the recent
    // hundred attempts.
    let attempts = noite
        .deployments_for(project, false, 100, MCP_ROLLBACK_LABEL)
        .await
        .map_err(super::platform_err)?;
    let prefix = sha.to_ascii_lowercase();
    // Match DISTINCT commits, not attempt rows: one commit can have several
    // qualifying attempts (a served success that a newer generation
    // superseded, then a rollback attempt for the same sha). A prefix that
    // names one commit is unambiguous no matter how many attempts it has.
    let matches: std::collections::BTreeSet<String> = attempts
        .iter()
        .filter(|info| {
            // `superseded` is a candidate, not proof the attempt served:
            // Noite can close a queued attempt as superseded too. A
            // host-interrupted `stalled` run never qualifies, and a preview
            // build never serves.
            (info.status == "success"
                || (info.status == "stalled"
                    && info.platform_status.as_deref() == Some("superseded")))
                && info.sha.starts_with(&prefix)
        })
        .map(|info| info.sha.clone())
        .collect();
    let target = match matches.len() {
        0 => {
            return Err(ToolError::invalid_argument(format!(
                "{sha:?} is not a deployed commit of {:?}; preview builds never serve, so pick a sha from history whose production deploy succeeded",
                app.slug
            )))
        }
        1 => matches.into_iter().next().expect("one match"),
        _ => {
            return Err(ToolError::invalid_argument(format!(
                "{sha:?} matches more than one deployed commit of {:?}; give more of the sha",
                app.slug
            )))
        }
    };
    // "Nothing serving" and "already serves" are decided from the
    // production attempts themselves: Noite's plain-text 4xx bodies are
    // genericized by its response policy, so message matching never fires.
    if let Some(current) = attempts.iter().find(|info| info.status == "success") {
        if current.sha == target {
            return Err(ToolError::invalid_argument(format!(
                "cannot roll back to {target}: that commit already serves production"
            )));
        }
    }
    // The daily budget is claimed after the cheap checks and before the
    // rollback: a refused rollback costs nothing, and one whose commit
    // never happens gives the claim back.
    super::check_no_drain(state)?;
    super::claim_rollback(&state.pool, &app.id).await?;
    let refund = async || {
        if let Err(err) = super::refund_rollback(&state.pool, &app.id).await {
            tracing::warn!("rollback refund failed: {err:#}");
        }
    };
    if let Err(err) = super::check_build_quota(&state.pool, &state.plans_url(), &app.owner_id).await
    {
        refund().await;
        return Err(err);
    }
    if let Err(err) = super::check_storage_writable(&state.pool, &state.plans_url(), app).await {
        refund().await;
        return Err(err);
    }
    let author = noreply_author(account_id, email, &state.domain);
    let result = match backend
        .rollback(&target, &author.name, &author.email, MCP_ROLLBACK_LABEL)
        .await
    {
        Ok(result) => result,
        Err(err) => {
            refund().await;
            return Err(match err {
                // Noite's response policy genericizes plain-text conflicts,
                // so the code is all that survives: report it as a typed
                // conflict naming the target instead of a bare internal.
                crate::platform::PlatformError::Api { status: 409, .. }
                | crate::platform::PlatformError::Conflict { .. } => ToolError::new(
                    "conflict",
                    format!("cannot roll back to {target}: the server refused the rollback"),
                ),
                crate::platform::PlatformError::Commit(commit) => match *commit {
                    CommitError::BadRollback { target, reason } => ToolError::invalid_argument(
                        format!("cannot roll back to {target}: {reason}"),
                    ),
                    other => ToolError::from_commit(other),
                },
                other => {
                    super::platform_write_err(backend, MCP_ROLLBACK_LABEL, other, MovedHint::Commit)
                        .await
                }
            });
        }
    };
    // Rollbacks don't count as code changes (spec §14.1).
    let deploy_id = match result.deploy_id {
        Some(id) => id,
        // The rollback drove no deployment itself: trigger the restore
        // commit's deploy explicitly so the rollback never lands silent.
        None => match noite
            .ensure_production_deploy(
                project,
                &result.sha,
                &super::write_key("deploy"),
                MCP_ROLLBACK_LABEL,
            )
            .await
        {
            Ok(info) => info.deploy_id,
            Err(err) => {
                return Err(super::platform_write_err(
                    backend,
                    MCP_ROLLBACK_LABEL,
                    err,
                    MovedHint::Commit,
                )
                .await);
            }
        },
    };
    let deploy = super::await_noite_deploy(
        state,
        backend,
        noite,
        project,
        Some(state.app_url(&app.slug)),
        &result.sha,
        &deploy_id,
        wait,
        MCP_ROLLBACK_LABEL,
        started,
    )
    .await?;
    let summary = format!(
        "Rolled back to {} ({}).",
        &target[..12.min(target.len())],
        deploy["status"].as_str().unwrap_or("")
    );
    let structured = json!({"commit": {"sha": result.sha}, "deploy": deploy});
    Ok(super::ok_deploy(
        summary,
        &structured["deploy"].clone(),
        structured,
    ))
}

/// The shared rollback path: the MCP tool and the console endpoint both run
/// here, so the target checks, the daily quota and the
/// new-commit-then-deploy shape are identical. `app` must already be
/// role-checked by the caller (MCP's `visible_app` and the console's
/// `mutation_app` refuse role-less slugs as `not_found`; owner-only callers
/// answer 403 before reaching here).
pub async fn rollback_to(
    state: &McpState,
    app: &App,
    account_id: &str,
    email: &str,
    sha: &str,
    wait: bool,
) -> Result<Value, ToolError> {
    check_rev("sha", sha)?;
    // At most one rollback runs per app: a second one fails fast instead of
    // queueing another full build behind the first.
    let _guard = state.rollback_locks.try_lock(&app.id).ok_or_else(|| {
        ToolError::rate_limited(
            "another rollback is already running for this app; wait for it to finish",
            30,
        )
    })?;
    // Coalesce: a deploy already queued or running for this app wins over a
    // new rollback commit. Report it (awaited or not) instead of building.
    let backend = crate::platform::backend_for(state, app).map_err(super::platform_err)?;
    if let crate::platform::Backend::Noite(noite, project) = &backend {
        return noite_rollback_to(
            state, app, &backend, noite, project, account_id, email, sha, wait,
        )
        .await;
    }
    if let Some(row) = super::latest_deploy(&state.pool, &app.id).await? {
        if !super::is_terminal(&row.status) {
            let deploy = super::await_row(
                state,
                app,
                Some(&row.deploy_id),
                wait,
                crate::deploy::DeployKind::Main,
            )
            .await?;
            let structured = json!({"commit": {"sha": row.sha}, "deploy": deploy});
            let summary = format!(
                "A deploy is already running; reporting it instead of a new rollback ({}).",
                structured["deploy"]["status"].as_str().unwrap_or("")
            );
            return Ok(ok_deploy(
                summary,
                &structured["deploy"].clone(),
                structured,
            ));
        }
    }
    // The target must be an earlier successful deploy: its tree is known
    // good, so review is a cache hit and the fleet can adopt it.
    // Agents quote short shas from `history`: a prefix names the target when
    // it matches exactly one successfully deployed commit. `check_rev` above
    // already limited the input to hex, so it carries no LIKE wildcards.
    let matches = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT sha FROM deploy \
         WHERE app_id = ?1 AND status = 'success' AND sha LIKE ?2 || '%' LIMIT 2",
    )
    .bind(&app.id)
    .bind(sha.to_ascii_lowercase())
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;
    let target = match matches.as_slice() {
        [one] => one.clone(),
        [] => {
            return Err(ToolError::invalid_argument(format!(
                "{sha:?} is not a successfully deployed commit of {:?}; pick a sha from history whose deploy succeeded",
                app.slug
            )))
        }
        _ => {
            return Err(ToolError::invalid_argument(format!(
                "{sha:?} matches more than one deployed commit of {:?}; give more of the sha",
                app.slug
            )))
        }
    };
    // Admission before the budget claim and any ref effect: a fenced app
    // refuses without spending the rollback, and an admitted rollback drains
    // before an export reads the repo.
    let admitted = match state.sync.admit(&state.pool, &app.id, "rollback").await {
        Ok(admitted) => admitted,
        Err(denied) => return Err(super::source_refusal(denied)),
    };
    // The daily budget is claimed after the cheap checks and before the git
    // work: a refused or redundant rollback costs nothing, and a rollback
    // whose commit never happens gives the claim back.
    // A handoff refuses before the budget claim, so a retry costs nothing.
    super::check_no_drain(state)?;
    super::claim_rollback(&state.pool, &app.id).await?;
    // A refused build spends nothing: the rollback budget is refunded, so a
    // capped account can still roll back after midnight.
    if let Err(err) = super::check_build_quota(&state.pool, &state.plans_url(), &app.owner_id).await
    {
        if let Err(refund) = super::refund_rollback(&state.pool, &app.id).await {
            tracing::warn!("rollback refund failed: {refund:#}");
        }
        return Err(err);
    }
    // A frozen app refuses the write like a capped build does: same refund.
    if let Err(err) = super::check_storage_writable(&state.pool, &state.plans_url(), app).await {
        if let Err(refund) = super::refund_rollback(&state.pool, &app.id).await {
            tracing::warn!("rollback refund failed: {refund:#}");
        }
        return Err(err);
    }
    let author = noreply_author(account_id, email, &state.domain);
    let sha = match git::commit::rollback(
        &state.store,
        &state.git,
        &admitted,
        &app.slug,
        &target,
        &author,
    )
    .await
    {
        Ok(sha) => sha,
        Err(e) => {
            if let Err(refund) = super::refund_rollback(&state.pool, &app.id).await {
                tracing::warn!("rollback refund failed: {refund:#}");
            }
            return Err(match e {
                CommitError::BadRollback { target, reason } => {
                    ToolError::invalid_argument(format!("cannot roll back to {target}: {reason}"))
                }
                other => ToolError::from_commit(other),
            });
        }
    };
    drop(admitted);
    // Rollbacks don't count as code changes (spec §14.1).
    let deploy = run_deploy(state, app, &sha, wait).await?;
    let summary = format!(
        "Rolled back to {} ({}).",
        &target[..12.min(target.len())],
        deploy["status"].as_str().unwrap_or("")
    );
    let structured = json!({"commit": {"sha": sha}, "deploy": deploy});
    Ok(ok_deploy(
        summary,
        &structured["deploy"].clone(),
        structured,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATCH: &str =
        "diff --git a/a.ts b/a.ts\n+++ b/a.ts\n+hi\ndiff --git a/b.ts b/b.ts\n+++ b/b.ts\n+yo\n";

    #[test]
    fn filter_patch_keeps_only_matching_sections() {
        assert_eq!(filter_patch(PATCH, &[]), PATCH);
        let kept = filter_patch(PATCH, &["b.ts".to_string()]);
        assert!(kept.contains("diff --git a/b.ts"), "{kept}");
        assert!(!kept.contains("a/a.ts"), "{kept}");
        // No section matches: the patch narrows to nothing (the stat list
        // still names every file).
        assert_eq!(filter_patch(PATCH, &["nope.ts".to_string()]), String::new());
    }

    #[test]
    fn read_file_errors_keep_platform_codes() {
        use crate::platform::PlatformError as E;
        let (code, _) = read_file_err(
            "a.ts",
            E::Api {
                status: 404,
                message: "no such file".to_string(),
            },
        );
        assert_eq!(code, "not_found");
        let (code, msg) = read_file_err(
            "a.ts",
            E::Api {
                status: 429,
                message: "slow down".to_string(),
            },
        );
        assert_eq!(code, "rate_limited");
        assert_eq!(msg, "slow down");
        // The local sniffs stay: a missing file is not_found even though
        // it arrives as Internal.
        let (code, _) = read_file_err("a.ts", E::Internal(anyhow::anyhow!("a.ts not found")));
        assert_eq!(code, "not_found");
    }

    const DIR_PATCH: &str = "diff --git a/src/a.ts b/src/a.ts\n+++ b/src/a.ts\n+hi\n\
         diff --git a/other/b.ts b/other/b.ts\n+++ b/other/b.ts\n+yo\n";

    #[test]
    fn filter_patch_matches_directory_prefixes() {
        let kept = filter_patch(DIR_PATCH, &["src".to_string()]);
        assert!(kept.contains("src/a.ts"), "{kept}");
        assert!(!kept.contains("other/b.ts"), "{kept}");
        // Exact files still match, and a trailing slash is tolerated.
        assert!(filter_patch(DIR_PATCH, &["src/a.ts".to_string()]).contains("src/a.ts"));
        assert!(filter_patch(DIR_PATCH, &["src/".to_string()]).contains("src/a.ts"));
        // A bare filename prefix is not a directory: `sr` matches nothing.
        assert_eq!(filter_patch(DIR_PATCH, &["sr".to_string()]), String::new());
    }

    const SPACE_PATCH: &str = "diff --git a/a b/name.ts b/a b/name.ts\n+++ b/a b/name.ts\n+hi\n\
         diff --git a/plain.ts b/plain.ts\n+++ b/plain.ts\n+yo\n";
    // "grüße.ts" as git C-quotes it with core.quotePath (the default).
    const QUOTED_PATCH: &str =
        "diff --git \"a/gr\\303\\274\\303\\237e.ts\" \"b/gr\\303\\274\\303\\237e.ts\"\n+++ b/gr.ts\n+hi\n\
         diff --git a/plain.ts b/plain.ts\n+++ b/plain.ts\n+yo\n";

    #[test]
    fn filter_patch_parses_spaced_names() {
        let kept = filter_patch(SPACE_PATCH, &["a b".to_string()]);
        assert!(kept.contains("a b/name.ts"), "{kept}");
        assert!(!kept.contains("plain.ts"), "{kept}");
        // The b-side alone never names the file: `name.ts` matches nothing.
        assert_eq!(
            filter_patch(SPACE_PATCH, &["name.ts".to_string()]),
            String::new()
        );
    }

    #[test]
    fn filter_patch_unquotes_c_quoted_names() {
        let kept = filter_patch(QUOTED_PATCH, &["grüße.ts".to_string()]);
        // The quoted section survives (header kept verbatim); the plain
        // section is filtered out.
        assert!(kept.contains("diff --git \"a/gr"), "{kept}");
        assert!(!kept.contains("plain.ts"), "{kept}");
        let kept = filter_patch(QUOTED_PATCH, &["plain.ts".to_string()]);
        assert!(kept.contains("plain.ts"), "{kept}");
        assert!(!kept.contains("gr\\303"), "{kept}");
    }

    #[test]
    fn select_patch_marks_only_byte_cuts() {
        // Narrowing a small patch to one file is selection, not a cut.
        let (shown, cut) = select_patch(PATCH, &["b.ts".to_string()], true);
        assert!(shown.contains("diff --git a/b.ts"), "{shown}");
        assert!(!cut);
        // An over-budget patch is cut even unfiltered.
        let big = "x\n".repeat(30_000);
        let (shown, cut) = select_patch(&big, &[], true);
        assert!(shown.len() <= super::MAX_SHOW_PATCH_BYTES);
        assert!(cut);
    }
}
