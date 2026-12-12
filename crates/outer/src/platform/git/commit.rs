// Derived from noite apps/runner/src/host/web_commit.rs @ 58a977a (Apache-2.0).
// Outer change: single ref (main), Store-backed publish via super::manifest,
// exact-match edits, rollback, and import_dir are new; branch/preview paths
// are gone.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::manifest;
use crate::platform::commit::{
    Author, ClosestRegion, CommitChanges, CommitError, CommitRequest, Edit, EditFailure,
    EditMismatches, Insert, LineEdit, Move, WriteBody, MAX_CLOSEST_LINES, MAX_COMMIT_BYTES,
    MAX_DELETES, MAX_MESSAGE_CHARS, MAX_MOVES, MAX_PATCH_BYTES, MAX_PATH_CHARS, MAX_TEXT_BYTES,
    MAX_UPLOAD_BYTES, MAX_WRITES_EDITS,
};

/// One decoded file, ready for the scratch index. Callers treat this as
/// opaque: build an empty `Vec` and hand it to [`apply_changes`].
pub struct RawFile {
    pub(crate) path: String,
    pub(crate) bytes: Vec<u8>,
}

fn validate_message(message: &str) -> Result<String, CommitError> {
    let trimmed = message.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_MESSAGE_CHARS {
        return Err(CommitError::BadMessage);
    }
    Ok(trimmed.to_string())
}

fn validate_author(author: &Author) -> Result<(), CommitError> {
    let name = author.name.trim();
    if name.is_empty() || name.chars().count() > 100 || name.contains(['\n', '\r']) {
        return Err(CommitError::BadAuthor(
            "name must be 1-100 chars, one line".to_string(),
        ));
    }
    if author.email.is_empty()
        || author.email.len() > 254
        || !author.email.contains('@')
        || author.email.contains(['\n', '\r', ' '])
    {
        return Err(CommitError::BadAuthor(
            "email must look like a@b".to_string(),
        ));
    }
    Ok(())
}

/// Reject worktree escapes and git internals before a path touches git.
fn validate_path(path: &str) -> Result<(), CommitError> {
    let bad = |reason: &'static str| CommitError::BadPath {
        path: path.to_string(),
        reason,
    };
    if path.is_empty() {
        return Err(bad("must not be empty"));
    }
    if path.chars().count() > MAX_PATH_CHARS {
        return Err(bad("longer than 512 chars"));
    }
    if path.starts_with('/') {
        return Err(bad("must be relative, not absolute"));
    }
    if path.contains('\\') {
        return Err(bad("must not contain backslashes"));
    }
    if path.contains('\0') {
        return Err(bad("must not contain NUL"));
    }
    for comp in path.split('/') {
        if comp.is_empty() {
            return Err(bad("must not contain empty segments"));
        }
        if comp == "." {
            return Err(bad("must not contain `.`"));
        }
        if comp == ".." {
            return Err(bad("must not escape with `..`"));
        }
        if comp == ".git" {
            return Err(bad("must not touch `.git`"));
        }
    }
    Ok(())
}

/// Reject bad file moves before anything touches git: same path, duplicate
/// ends, a `from` that is also written, edited (exact, line or insert) or
/// deleted, and a `to` that collides with a write, an edit or a delete. A
/// `to` that is another move's `from` stays allowed: that is a chain (or
/// swap), which [`build_commit`] resolves from the parent tree. The
/// parent-tree checks (a `from` must be a blob, a `to` must be free) happen
/// in [`build_commit`].
fn validate_moves(changes: &CommitChanges, deletes: &[String]) -> Result<(), CommitError> {
    let edited = |path: &str| {
        changes.edits.iter().any(|e| e.path == path)
            || changes.line_edits.iter().any(|e| e.path == path)
            || changes.inserts.iter().any(|i| i.path == path)
    };
    let mut froms = HashSet::new();
    let mut tos = HashSet::new();
    for m in &changes.moves {
        validate_path(&m.from)?;
        validate_path(&m.to)?;
        if m.from == m.to {
            return Err(CommitError::BadMove(format!("{} targets itself", m.from)));
        }
        if !froms.insert(m.from.as_str()) {
            return Err(CommitError::BadMove(format!("{} is moved twice", m.from)));
        }
        if !tos.insert(m.to.as_str()) {
            return Err(CommitError::BadMove(format!("{} is a target twice", m.to)));
        }
        if deletes.contains(&m.from) {
            return Err(CommitError::BadMove(format!("{} is also deleted", m.from)));
        }
        if changes.writes.iter().any(|f| f.path == m.from) || edited(&m.from) {
            return Err(CommitError::BadMove(format!("{} is also written", m.from)));
        }
        if changes.writes.iter().any(|f| f.path == m.to) {
            return Err(CommitError::BadMove(format!("{} is also written", m.to)));
        }
        if edited(&m.to) {
            return Err(CommitError::BadMove(format!("{} is also edited", m.to)));
        }
        if deletes.contains(&m.to) {
            return Err(CommitError::BadMove(format!("{} is also deleted", m.to)));
        }
    }
    Ok(())
}

/// `expect_blob` must be the full 40-hex blob id `read_files` reported for
/// the file. Malformed ids are the caller's bug (`invalid_argument`); a
/// well-formed but stale id fails later with [`CommitError::BlobConflict`].
fn validate_blob(path: &str, expect: Option<&str>) -> Result<(), CommitError> {
    if let Some(blob) = expect {
        if blob.len() != 40 || !blob.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(CommitError::InvalidEdit {
                path: path.to_string(),
                reason: "expect_blob must be the 40-hex blob id from read_files",
            });
        }
    }
    Ok(())
}

/// Line replaces in one file must not overlap, and an insert must not land
/// strictly inside a replaced range (its line would not survive). Bounds
/// against the file's line count need the base blob, so they are checked in
/// [`apply_line_ops`] with [`CommitError::OutOfRange`].
fn validate_line_overlap(line_edits: &[LineEdit], inserts: &[Insert]) -> Result<(), CommitError> {
    use std::collections::HashMap;
    let mut ranges: HashMap<&str, Vec<(u64, u64)>> = HashMap::new();
    for e in line_edits {
        ranges
            .entry(e.path.as_str())
            .or_default()
            .push((e.start_line, e.end_line));
    }
    for (path, mut spans) in ranges {
        spans.sort();
        for w in spans.windows(2) {
            if w[0].1 >= w[1].0 {
                return Err(CommitError::OverlappingLines {
                    path: path.to_string(),
                });
            }
        }
    }
    for i in inserts {
        if line_edits
            .iter()
            .any(|e| e.path == i.path && e.start_line <= i.after_line && i.after_line < e.end_line)
        {
            return Err(CommitError::OverlappingLines {
                path: i.path.clone(),
            });
        }
    }
    Ok(())
}

pub(crate) fn validate_request(req: &CommitRequest) -> Result<(String, Vec<RawFile>), CommitError> {
    let changes = &req.changes;
    if changes.writes.is_empty()
        && changes.edits.is_empty()
        && changes.line_edits.is_empty()
        && changes.inserts.is_empty()
        && changes.patch.is_none()
        && changes.moves.is_empty()
        && changes.deletes.is_empty()
    {
        return Err(CommitError::EmptyChange);
    }
    let touched = changes.writes.len()
        + changes.edits.len()
        + changes.line_edits.len()
        + changes.inserts.len();
    if touched > MAX_WRITES_EDITS {
        return Err(CommitError::TooManyFiles { count: touched });
    }
    if changes.moves.len() > MAX_MOVES {
        return Err(CommitError::TooManyMoves {
            count: changes.moves.len(),
        });
    }
    if changes.deletes.len() > MAX_DELETES {
        return Err(CommitError::TooManyDeletes {
            count: changes.deletes.len(),
        });
    }
    if let Some(patch) = changes.patch.as_deref() {
        if touched > 0 || !changes.moves.is_empty() || !changes.deletes.is_empty() {
            return Err(CommitError::MixedPatch);
        }
        if patch.len() > MAX_PATCH_BYTES {
            return Err(CommitError::PatchTooLarge { bytes: patch.len() });
        }
        if patch.trim().is_empty() {
            return Err(CommitError::BadPatch("patch is empty".to_string()));
        }
    }
    let message = validate_message(&req.message)?;
    validate_author(&req.author)?;
    let mut decoded = 0usize;
    let mut files = Vec::with_capacity(changes.writes.len());
    let mut seen_writes = HashSet::new();
    for f in &changes.writes {
        validate_path(&f.path)?;
        validate_blob(&f.path, f.expect_blob.as_deref())?;
        if !seen_writes.insert(f.path.as_str()) {
            return Err(CommitError::DuplicateWrite {
                path: f.path.clone(),
            });
        }
        let bytes = match &f.body {
            WriteBody::Text(text) => {
                if text.len() > MAX_TEXT_BYTES {
                    return Err(CommitError::TextTooLarge {
                        path: f.path.clone(),
                    });
                }
                if text.as_bytes().contains(&0) {
                    return Err(CommitError::HasNul {
                        path: f.path.clone(),
                    });
                }
                text.as_bytes().to_vec()
            }
            WriteBody::Base64(s) => {
                use base64::Engine as _;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(s)
                    .map_err(|source| CommitError::BadBase64 {
                        path: f.path.clone(),
                        source,
                    })?;
                if bytes.len() > MAX_UPLOAD_BYTES {
                    return Err(CommitError::FileTooLarge {
                        path: f.path.clone(),
                    });
                }
                bytes
            }
        };
        decoded += bytes.len();
        files.push(RawFile {
            path: f.path.clone(),
            bytes,
        });
    }
    if decoded > MAX_COMMIT_BYTES {
        return Err(CommitError::TotalTooLarge { bytes: decoded });
    }
    let line_touched = |path: &str| {
        changes.line_edits.iter().any(|e| e.path == path)
            || changes.inserts.iter().any(|i| i.path == path)
    };
    for path in &changes.deletes {
        validate_path(path)?;
        if changes.writes.iter().any(|f| &f.path == path)
            || changes.edits.iter().any(|e| &e.path == path)
            || line_touched(path)
        {
            return Err(CommitError::BothWrittenAndDeleted { path: path.clone() });
        }
    }
    // A file may carry several exact edits (applied in order); their
    // per-file CAS blobs must agree, since they all edit one base blob.
    let mut edit_blobs: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for e in &changes.edits {
        validate_path(&e.path)?;
        validate_blob(&e.path, e.expect_blob.as_deref())?;
        if let Some(blob) = e.expect_blob.as_deref() {
            if let Some(seen) = edit_blobs.insert(e.path.as_str(), blob) {
                if seen != blob {
                    return Err(CommitError::InvalidEdit {
                        path: e.path.clone(),
                        reason: "edits to one file must name the same expect_blob",
                    });
                }
            }
        }
        if seen_writes.contains(e.path.as_str()) {
            return Err(CommitError::BothWrittenAndEdited {
                path: e.path.clone(),
            });
        }
        if e.old.is_empty() {
            return Err(CommitError::InvalidEdit {
                path: e.path.clone(),
                reason: "`old` must not be empty",
            });
        }
    }
    for e in &changes.line_edits {
        validate_path(&e.path)?;
        validate_blob(&e.path, e.expect_blob.as_deref())?;
        if e.start_line < 1 {
            return Err(CommitError::InvalidEdit {
                path: e.path.clone(),
                reason: "start_line is 1-based",
            });
        }
        if e.end_line < e.start_line {
            return Err(CommitError::InvalidEdit {
                path: e.path.clone(),
                reason: "end_line must not precede start_line",
            });
        }
        if seen_writes.contains(e.path.as_str()) {
            return Err(CommitError::BothWrittenAndEdited {
                path: e.path.clone(),
            });
        }
        if changes.deletes.iter().any(|d| d == &e.path) {
            return Err(CommitError::BothWrittenAndDeleted {
                path: e.path.clone(),
            });
        }
    }
    for i in &changes.inserts {
        validate_path(&i.path)?;
        validate_blob(&i.path, i.expect_blob.as_deref())?;
        if seen_writes.contains(i.path.as_str()) {
            return Err(CommitError::BothWrittenAndEdited {
                path: i.path.clone(),
            });
        }
        if changes.deletes.iter().any(|d| d == &i.path) {
            return Err(CommitError::BothWrittenAndDeleted {
                path: i.path.clone(),
            });
        }
    }
    // Exact edits apply before line replaces and inserts, so a same-file
    // mix would interpret line numbers against the already-edited text.
    // Refuse it: the caller retries as two commits.
    for e in &changes.edits {
        if line_touched(&e.path) {
            return Err(CommitError::MixedLineOps {
                path: e.path.clone(),
            });
        }
    }
    validate_line_overlap(&changes.line_edits, &changes.inserts)?;
    validate_moves(changes, &changes.deletes)?;
    Ok((message, files))
}

/// Load one base blob as UTF-8 text with its blob sha. The blob must fit in
/// [`MAX_TEXT_BYTES`] (checked with `cat-file -s` before reading, so a huge
/// blob never lands in memory); a missing path is [`CommitError::NotFound`].
async fn read_text_blob(
    git_dir: &str,
    parent: &str,
    path: &str,
) -> Result<(String, String), CommitError> {
    let entry = tree_blob(git_dir, parent, path)
        .await
        .map_err(CommitError::Internal)?
        .ok_or_else(|| CommitError::NotFound {
            path: path.to_string(),
        })?;
    let size_out = manifest::run_git(
        &[git_dir, "cat-file", "-s", &entry.sha],
        &[],
        Duration::from_secs(15),
    )
    .await
    .map_err(CommitError::Internal)?;
    let size: usize = size_out
        .trim()
        .parse()
        .map_err(|_| CommitError::Internal(anyhow::anyhow!("bad blob size for {0}", path)))?;
    if size > MAX_TEXT_BYTES {
        return Err(CommitError::TextTooLarge {
            path: path.to_string(),
        });
    }
    let bytes = manifest::run_git_raw(
        &[git_dir, "cat-file", "-p", &entry.sha],
        &[],
        Duration::from_secs(30),
    )
    .await
    .map_err(CommitError::Internal)?;
    let content = std::str::from_utf8(&bytes).map_err(|_| CommitError::InvalidEdit {
        path: path.to_string(),
        reason: "file is not UTF-8 text",
    })?;
    Ok((content.to_string(), entry.sha))
}

/// Fail when `expect` (a validated 40-hex blob id) is not the blob at `path`
/// in the base commit. A missing file counts as `<missing>`, never as a
/// match, so deleting the file under the reader also conflicts.
async fn check_blob(
    git_dir: &str,
    parent: Option<&str>,
    path: &str,
    expect: Option<&str>,
) -> Result<(), CommitError> {
    let Some(expect) = expect else {
        return Ok(());
    };
    let current = match parent {
        Some(parent) => tree_blob(git_dir, parent, path)
            .await
            .map_err(CommitError::Internal)?
            .map(|entry| entry.sha),
        None => None,
    };
    if current.as_deref() != Some(expect) {
        return Err(CommitError::BlobConflict {
            path: path.to_string(),
            expected: expect.to_string(),
            current: current.unwrap_or_else(|| "<missing>".to_string()),
        });
    }
    Ok(())
}

/// Apply the content changes in `changes` against the base commit `parent`,
/// appending full-file results to `files` and patch deletes/renames to
/// `deletes`/`moves`. `commit`, `commit_preview` and `stage` share this, so
/// every path applies the same order with the same errors.
///
/// Order (a `patch` commit carries nothing else, so there is no interaction
/// with the rest): per-file blob checks first, then exact-match edits, then
/// line replaces and inserts, then the patch. A `patch` applies with exact
/// context; any reject fails the whole commit and appends nothing, so a
/// half-applied patch never lands.
pub async fn apply_changes(
    bare: &Path,
    parent: Option<&str>,
    changes: &CommitChanges,
    files: &mut Vec<RawFile>,
    deletes: &mut Vec<String>,
    moves: &mut Vec<Move>,
) -> Result<(), CommitError> {
    let git_dir = format!("--git-dir={}", bare.display());
    for (path, expect) in changes
        .writes
        .iter()
        .map(|f| (f.path.as_str(), f.expect_blob.as_deref()))
        .chain(
            changes
                .edits
                .iter()
                .map(|e| (e.path.as_str(), e.expect_blob.as_deref())),
        )
        .chain(
            changes
                .line_edits
                .iter()
                .map(|e| (e.path.as_str(), e.expect_blob.as_deref())),
        )
        .chain(
            changes
                .inserts
                .iter()
                .map(|i| (i.path.as_str(), i.expect_blob.as_deref())),
        )
    {
        check_blob(&git_dir, parent, path, expect).await?;
    }
    let mut total: usize = files.iter().map(|f| f.bytes.len()).sum();
    apply_edits(&git_dir, parent, &changes.edits, files, &mut total).await?;
    apply_line_ops(
        &git_dir,
        parent,
        &changes.line_edits,
        &changes.inserts,
        files,
        &mut total,
    )
    .await?;
    if let Some(patch) = changes.patch.as_deref() {
        apply_patch(&git_dir, parent, patch, files, deletes, moves, &mut total).await?;
    }
    Ok(())
}

/// Apply exact-match edits against the base commit's blobs. A file may carry
/// several edits: they apply in request order, each against the text the
/// previous ones left, so an `old` quoted from the file as read still
/// matches unless an earlier edit rewrote it. `old` must occur exactly once
/// unless `replace_all` (then at least once).
///
/// Every edit is checked before any is applied, so one bad `old` never hides
/// another: all failures come back in one [`CommitError::EditMismatches`].
/// A failed edit leaves its file's text unchanged for the edits after it.
///
/// Edits share the writes' caps: the base blob must fit in
/// [`MAX_TEXT_BYTES`] (checked with `cat-file -s` before reading, so a huge
/// blob never lands in memory), and each edit result must be UTF-8 without
/// NUL, fit in [`MAX_TEXT_BYTES`], and count toward the same
/// [`MAX_COMMIT_BYTES`] total as writes.
async fn apply_edits(
    git_dir: &str,
    parent: Option<&str>,
    edits: &[Edit],
    files: &mut Vec<RawFile>,
    total: &mut usize,
) -> Result<(), CommitError> {
    if edits.is_empty() {
        return Ok(());
    }
    let Some(parent) = parent else {
        return Err(CommitError::NotFound {
            path: edits[0].path.clone(),
        });
    };
    let mut failures = Vec::new();
    // Path → evolving text, in first-edit order so results are deterministic.
    let mut texts: Vec<(String, String)> = Vec::new();
    for (index, e) in edits.iter().enumerate() {
        let slot = match texts.iter().position(|(path, _)| *path == e.path) {
            Some(slot) => slot,
            None => {
                let (content, _) = read_text_blob(git_dir, parent, &e.path).await?;
                texts.push((e.path.clone(), content));
                texts.len() - 1
            }
        };
        let content = &texts[slot].1;
        let count = content.matches(&e.old).count();
        if count == 0 || (!e.replace_all && count > 1) {
            failures.push(EditFailure {
                index,
                path: e.path.clone(),
                matches: count,
                closest: (count == 0)
                    .then(|| closest_region(content, &e.old))
                    .flatten(),
            });
            continue;
        }
        let next = if e.replace_all {
            content.replace(&e.old, &e.new)
        } else {
            content.replacen(&e.old, &e.new, 1)
        };
        texts[slot].1 = next;
    }
    if !failures.is_empty() {
        return Err(CommitError::EditMismatches(EditMismatches(failures)));
    }
    for (path, next) in texts {
        push_text_result(&path, next, files, total)?;
    }
    Ok(())
}

/// Collapse every whitespace run: two lines that differ only in indentation
/// or spacing compare equal, so the closest-window search forgives them.
fn squish(line: &str) -> String {
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The window of `content`'s lines that best matches `old`: the window with
/// the most whitespace-normalised lines in common (multiset overlap, first
/// window wins ties). `None` when either side has no lines. The window is
/// `old`'s line count wide (or the whole file when shorter) and shows at
/// most [`MAX_CLOSEST_LINES`] lines.
fn closest_region(content: &str, old: &str) -> Option<ClosestRegion> {
    let old_lines: Vec<&str> = old.lines().collect();
    if old_lines.is_empty() {
        return None;
    }
    let file_lines: Vec<&str> = content.lines().collect();
    if file_lines.is_empty() {
        return None;
    }
    let old_norm: Vec<String> = old_lines.iter().map(|l| squish(l)).collect();
    let file_norm: Vec<String> = file_lines.iter().map(|l| squish(l)).collect();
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
    let shown = end.min(best + MAX_CLOSEST_LINES);
    let text: Vec<String> = file_lines[best..shown]
        .iter()
        .enumerate()
        .map(|(i, line)| format!("{}│ {line}", best + i + 1))
        .collect();
    let whitespace_only = width == old_norm.len()
        && file_norm[best..end] == old_norm[..]
        && file_lines[best..end] != old_lines[..];
    Some(ClosestRegion {
        start_line: (best + 1) as u64,
        end_line: shown as u64,
        text: text.join("\n"),
        whitespace_only,
    })
}

/// Check one produced text file against the caps and account its bytes, like
/// an exact-match edit result.
fn push_text_result(
    path: &str,
    content: String,
    files: &mut Vec<RawFile>,
    total: &mut usize,
) -> Result<(), CommitError> {
    if content.len() > MAX_TEXT_BYTES {
        return Err(CommitError::TextTooLarge {
            path: path.to_string(),
        });
    }
    if content.as_bytes().contains(&0) {
        return Err(CommitError::HasNul {
            path: path.to_string(),
        });
    }
    *total = total.saturating_add(content.len());
    if *total > MAX_COMMIT_BYTES {
        return Err(CommitError::TotalTooLarge { bytes: *total });
    }
    match files.iter_mut().find(|f| f.path == path) {
        Some(f) => f.bytes = content.into_bytes(),
        None => files.push(RawFile {
            path: path.to_string(),
            bytes: content.into_bytes(),
        }),
    }
    Ok(())
}

/// Apply line replaces and inserts for every touched file in one ascending
/// pass over the original `read_files` numbering: replaces run first at
/// their range, inserts run after the line they follow (several inserts at
/// one line run in input order). An insert after a replaced range's last
/// line lands after the new block.
///
/// Line ops edit lines, not the file terminator: the trailing-newline state
/// is preserved (an empty result stays empty). The only exception is an
/// empty file, which has no state to preserve: there the inserted text's
/// ending decides.
async fn apply_line_ops(
    git_dir: &str,
    parent: Option<&str>,
    line_edits: &[LineEdit],
    inserts: &[Insert],
    files: &mut Vec<RawFile>,
    total: &mut usize,
) -> Result<(), CommitError> {
    if line_edits.is_empty() && inserts.is_empty() {
        return Ok(());
    }
    use std::collections::HashMap;
    let mut order: Vec<&str> = Vec::new();
    let mut grouped: HashMap<&str, (Vec<&LineEdit>, Vec<&Insert>)> = HashMap::new();
    for e in line_edits {
        grouped
            .entry(e.path.as_str())
            .or_insert_with(|| {
                order.push(e.path.as_str());
                (Vec::new(), Vec::new())
            })
            .0
            .push(e);
    }
    for i in inserts {
        grouped
            .entry(i.path.as_str())
            .or_insert_with(|| {
                order.push(i.path.as_str());
                (Vec::new(), Vec::new())
            })
            .1
            .push(i);
    }
    for path in order {
        let (replaces, insertions) = &grouped[path];
        // The exact-edit result when this file was also exactly edited
        // (exact edits run first), else the base blob.
        let base_text = match files.iter().find(|f| f.path == path) {
            Some(f) => String::from_utf8(f.bytes.clone()).map_err(|_| {
                CommitError::Internal(anyhow::anyhow!("edit result for {path} is not UTF-8"))
            })?,
            None => {
                let Some(parent) = parent else {
                    return Err(CommitError::NotFound {
                        path: path.to_string(),
                    });
                };
                read_text_blob(git_dir, parent, path).await?.0
            }
        };
        let lines: Vec<&str> = base_text.lines().collect();
        let n = lines.len() as u64;
        let base_trailing = base_text.ends_with('\n');
        let mut reps: Vec<&LineEdit> = replaces.to_vec();
        reps.sort_by_key(|e| e.start_line);
        for e in &reps {
            if e.end_line > n {
                return Err(CommitError::OutOfRange {
                    path: path.to_string(),
                    start_line: e.start_line,
                    end_line: e.end_line,
                    total: n,
                });
            }
        }
        for i in insertions.iter() {
            if i.after_line > n {
                return Err(CommitError::InsertOutOfRange {
                    path: path.to_string(),
                    after_line: i.after_line,
                    total: n,
                });
            }
        }
        let mut out: Vec<String> = Vec::new();
        for i in insertions.iter().filter(|i| i.after_line == 0) {
            out.extend(i.text.lines().map(str::to_string));
        }
        let mut ri = 0usize;
        let mut line = 1u64;
        while line <= n {
            if ri < reps.len() && reps[ri].start_line == line {
                let e = reps[ri];
                out.extend(e.new.lines().map(str::to_string));
                for i in insertions.iter().filter(|i| i.after_line == e.end_line) {
                    out.extend(i.text.lines().map(str::to_string));
                }
                line = e.end_line + 1;
                ri += 1;
                continue;
            }
            out.push(lines[(line - 1) as usize].to_string());
            for i in insertions.iter().filter(|i| i.after_line == line) {
                out.extend(i.text.lines().map(str::to_string));
            }
            line += 1;
        }
        let trailing = if out.is_empty() {
            false
        } else if n == 0 {
            insertions
                .iter()
                .rev()
                .find(|i| i.after_line == 0)
                .is_some_and(|last| last.text.ends_with('\n'))
        } else {
            base_trailing
        };
        let mut content = out.join("\n");
        if trailing {
            content.push('\n');
        }
        push_text_result(path, content, files, total)?;
    }
    Ok(())
}

/// One hunk line: ` ` context, `-` removal, `+` addition, or the
/// `\ No newline at end of file` marker, which always directly follows the
/// line it applies to.
#[derive(Debug, Clone)]
enum HunkLine {
    Context(String),
    Remove(String),
    Add(String),
    NoNewline,
}

/// One hunk: `old_start` is 1-based (`Some(0)` with an empty old range means
/// before line 1); `None` is a Codex bare `@@`, located by unique context.
#[derive(Debug, Clone)]
struct Hunk {
    old_start: Option<u64>,
    old_count: u64,
    new_count: u64,
    /// False for Codex bare `@@` hunks, whose counts are inferred.
    numbered: bool,
    lines: Vec<HunkLine>,
}

/// One file block of a patch: either side is `None` for `/dev/null`.
#[derive(Debug, Clone)]
struct PatchFile {
    old_path: Option<String>,
    new_path: Option<String>,
    rename_from: Option<String>,
    rename_to: Option<String>,
    hunks: Vec<Hunk>,
}

/// What a [`PatchFile`] does, resolved before anything is read.
#[derive(Debug, Clone)]
enum PatchKind {
    Add(String),
    Delete(String),
    Modify(String),
    Rename { from: String, to: String },
}

/// Parse a unified diff, or a Codex `*** Begin Patch` block when it starts
/// with that marker, into its file blocks.
fn parse_patch(patch: &str) -> Result<Vec<PatchFile>, CommitError> {
    if patch.trim_start().starts_with("*** Begin Patch") {
        parse_codex_patch(patch)
    } else {
        parse_unified_patch(patch)
    }
}

/// Every base-tree path a patch will read: the old side of a modify, a
/// delete, or a rename (adds read nothing). The hosted materializer fetches
/// exactly these blobs before applying the patch, so a delete or a rename
/// never reaches a `cat-file` on an unfetched object and an add never
/// demands a base file that does not exist.
pub(crate) fn patch_base_paths(patch: &str) -> Result<Vec<String>, CommitError> {
    let parsed = parse_patch(patch)?;
    if parsed.is_empty() {
        return Err(CommitError::BadPatch("patch touches no files".to_string()));
    }
    let mut paths = Vec::new();
    for file in &parsed {
        match patch_kind(file)? {
            PatchKind::Add(_) => {}
            PatchKind::Delete(path) | PatchKind::Modify(path) => paths.push(path),
            PatchKind::Rename { from, .. } => paths.push(from),
        }
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// Parse `patch` (unified diff, or Codex `*** Begin Patch` when it starts
/// with that marker) and apply every file against the base commit `parent`,
/// appending results to `files` and patch deletes/renames to
/// `deletes`/`moves`. Nothing is appended when any file fails, so a
/// rejected hunk fails the whole commit atomically.
async fn apply_patch(
    git_dir: &str,
    parent: Option<&str>,
    patch: &str,
    files: &mut Vec<RawFile>,
    deletes: &mut Vec<String>,
    moves: &mut Vec<Move>,
    total: &mut usize,
) -> Result<(), CommitError> {
    let parsed = parse_patch(patch)?;
    if parsed.is_empty() {
        return Err(CommitError::BadPatch("patch touches no files".to_string()));
    }
    if parsed.len() > MAX_WRITES_EDITS {
        return Err(CommitError::TooManyFiles {
            count: parsed.len(),
        });
    }
    let mut kinds = Vec::with_capacity(parsed.len());
    let mut seen = HashSet::new();
    for f in &parsed {
        let kind = patch_kind(f)?;
        let target = match &kind {
            PatchKind::Add(p) | PatchKind::Delete(p) | PatchKind::Modify(p) => p.clone(),
            PatchKind::Rename { to, .. } => to.clone(),
        };
        validate_path(&target)?;
        if !seen.insert(target.clone()) {
            return Err(CommitError::BadPatch(format!(
                "patch touches {target} twice"
            )));
        }
        kinds.push(kind);
    }
    let mut new_files = Vec::new();
    let mut new_deletes = Vec::new();
    let mut new_moves = Vec::new();
    for (f, kind) in parsed.iter().zip(kinds) {
        apply_patch_file(
            git_dir,
            parent,
            f,
            &kind,
            &mut new_files,
            &mut new_deletes,
            &mut new_moves,
            total,
        )
        .await?;
    }
    files.extend(new_files);
    deletes.extend(new_deletes);
    moves.extend(new_moves);
    Ok(())
}

/// Resolve what a parsed file block does. Renames come only from explicit
/// `rename from`/`rename to` headers (or Codex `*** Move to:`): differing
/// `---`/`+++` paths without them are refused, so the classic
/// `--- foo.orig` / `+++ foo` pair never renames by accident.
fn patch_kind(f: &PatchFile) -> Result<PatchKind, CommitError> {
    match (&f.rename_from, &f.rename_to) {
        (Some(from), Some(to)) => {
            validate_path(from)?;
            validate_path(to)?;
            if from == to {
                return Err(CommitError::BadMove(format!("{from} targets itself")));
            }
            return Ok(PatchKind::Rename {
                from: from.clone(),
                to: to.clone(),
            });
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(CommitError::BadPatch(
                "rename needs both `rename from` and `rename to`".to_string(),
            ));
        }
        (None, None) => {}
    }
    match (&f.old_path, &f.new_path) {
        (None, Some(new)) => Ok(PatchKind::Add(new.clone())),
        (Some(old), None) => Ok(PatchKind::Delete(old.clone())),
        (Some(old), Some(new)) if old == new => Ok(PatchKind::Modify(new.clone())),
        (Some(old), Some(new)) => Err(CommitError::BadPatch(format!(
            "patch renames {old} to {new} without `rename from`/`rename to` headers"
        ))),
        (None, None) => Err(CommitError::BadPatch(
            "patch file block has no paths".to_string(),
        )),
    }
}

/// Apply one parsed file: check existence against the base tree, run the
/// hunks, and stage the result.
#[allow(clippy::too_many_arguments)]
async fn apply_patch_file(
    git_dir: &str,
    parent: Option<&str>,
    f: &PatchFile,
    kind: &PatchKind,
    files: &mut Vec<RawFile>,
    deletes: &mut Vec<String>,
    moves: &mut Vec<Move>,
    total: &mut usize,
) -> Result<(), CommitError> {
    let Some(parent) = parent else {
        let path = match kind {
            PatchKind::Add(p) | PatchKind::Delete(p) | PatchKind::Modify(p) => p.clone(),
            PatchKind::Rename { from, .. } => from.clone(),
        };
        return Err(CommitError::NotFound { path });
    };
    match kind {
        PatchKind::Add(path) => {
            if tree_blob(git_dir, parent, path)
                .await
                .map_err(CommitError::Internal)?
                .is_some()
            {
                return Err(CommitError::BadPatch(format!(
                    "{path} already exists; a patch can only add new files"
                )));
            }
            let (lines, trailing) = apply_hunks(&[], false, &f.hunks, path)?;
            let mut content = lines.join("\n");
            if trailing {
                content.push('\n');
            }
            push_text_result(path, content, files, total)?;
        }
        PatchKind::Delete(path) => {
            if tree_blob(git_dir, parent, path)
                .await
                .map_err(CommitError::Internal)?
                .is_none()
            {
                return Err(CommitError::NotFound { path: path.clone() });
            }
            if !f.hunks.is_empty() {
                // A delete hunk removes every line; anything left behind
                // means the hunk is stale.
                let (base, _) = read_text_blob(git_dir, parent, path).await?;
                let old: Vec<String> = base.lines().map(str::to_string).collect();
                let (lines, _) = apply_hunks(&old, base.ends_with('\n'), &f.hunks, path)?;
                if !lines.is_empty() {
                    return Err(CommitError::PatchReject {
                        file: path.clone(),
                        hunk: f.hunks.len(),
                        reason: "delete hunk leaves lines behind".to_string(),
                    });
                }
            }
            deletes.push(path.clone());
        }
        PatchKind::Modify(path) => {
            let (base, _) = read_text_blob(git_dir, parent, path).await?;
            let old: Vec<String> = base.lines().map(str::to_string).collect();
            let (lines, trailing) = apply_hunks(&old, base.ends_with('\n'), &f.hunks, path)?;
            let mut content = lines.join("\n");
            if trailing {
                content.push('\n');
            }
            push_text_result(path, content, files, total)?;
        }
        PatchKind::Rename { from, to } => {
            if tree_blob(git_dir, parent, from)
                .await
                .map_err(CommitError::Internal)?
                .is_none()
            {
                return Err(CommitError::NotFound { path: from.clone() });
            }
            if tree_blob(git_dir, parent, to)
                .await
                .map_err(CommitError::Internal)?
                .is_some()
            {
                return Err(CommitError::BadPatch(format!("{to} already exists")));
            }
            if f.hunks.is_empty() {
                moves.push(Move {
                    from: from.clone(),
                    to: to.clone(),
                });
            } else {
                let (base, _) = read_text_blob(git_dir, parent, from).await?;
                let old: Vec<String> = base.lines().map(str::to_string).collect();
                let (lines, trailing) = apply_hunks(&old, base.ends_with('\n'), &f.hunks, to)?;
                let mut content = lines.join("\n");
                if trailing {
                    content.push('\n');
                }
                // The move re-points the blob and the write carries the
                // modified content; [`build_commit`] applies moves first.
                moves.push(Move {
                    from: from.clone(),
                    to: to.clone(),
                });
                let len = content.len();
                if len > MAX_TEXT_BYTES {
                    return Err(CommitError::TextTooLarge { path: to.clone() });
                }
                if content.as_bytes().contains(&0) {
                    return Err(CommitError::HasNul { path: to.clone() });
                }
                *total = total.saturating_add(len);
                if *total > MAX_COMMIT_BYTES {
                    return Err(CommitError::TotalTooLarge { bytes: *total });
                }
                files.push(RawFile {
                    path: to.clone(),
                    bytes: content.into_bytes(),
                });
            }
        }
    }
    Ok(())
}

/// Run a file's hunks over its lines with exact context. `old_trailing` is
/// the base file's trailing-newline state. Returns the new lines and their
/// trailing-newline state: false when the last emitted line carries a
/// `\ No newline` marker, true when a hunk touches end-of-file, else the
/// base state.
fn apply_hunks(
    old_lines: &[String],
    old_trailing: bool,
    hunks: &[Hunk],
    file: &str,
) -> Result<(Vec<String>, bool), CommitError> {
    // Markers must directly follow a content line; a marker after an added
    // or context line must sit on the file's last emitted new line (it
    // states the new file has no trailing newline), while a marker after a
    // removal only notes the old side and is ignored.
    for (hi, h) in hunks.iter().enumerate() {
        for (li, line) in h.lines.iter().enumerate() {
            if matches!(line, HunkLine::NoNewline) {
                match li.checked_sub(1).and_then(|p| h.lines.get(p)) {
                    Some(HunkLine::Context(_))
                    | Some(HunkLine::Remove(_))
                    | Some(HunkLine::Add(_)) => {}
                    _ => {
                        return Err(CommitError::BadPatch(format!(
                            "stray `\\ No newline at end of file` marker in hunk {} of {file}",
                            hi + 1
                        )));
                    }
                }
            }
        }
    }
    let mut last_emit: Option<(usize, usize)> = None;
    for (hi, h) in hunks.iter().enumerate() {
        for (li, line) in h.lines.iter().enumerate() {
            if matches!(line, HunkLine::Context(_) | HunkLine::Add(_)) {
                last_emit = Some((hi, li));
            }
        }
    }
    for (hi, h) in hunks.iter().enumerate() {
        for (li, line) in h.lines.iter().enumerate() {
            if matches!(line, HunkLine::NoNewline) {
                let prev = li.checked_sub(1).and_then(|p| h.lines.get(p));
                if matches!(prev, Some(HunkLine::Add(_) | HunkLine::Context(_)))
                    && last_emit != Some((hi, li - 1))
                {
                    return Err(CommitError::BadPatch(format!(
                        "stray `\\ No newline at end of file` marker in hunk {} of {file}",
                        hi + 1
                    )));
                }
            }
        }
    }
    let marked_final = last_emit
        .is_some_and(|(hi, li)| matches!(hunks[hi].lines.get(li + 1), Some(HunkLine::NoNewline)));
    let mut new_lines: Vec<String> = Vec::new();
    let mut cursor = 0usize;
    let mut touches_eof = false;
    for (hi, h) in hunks.iter().enumerate() {
        let hunk_no = hi + 1;
        let reject = |reason: String| CommitError::PatchReject {
            file: file.to_string(),
            hunk: hunk_no,
            reason,
        };
        let start = match h.old_start {
            Some(s) => {
                if s == 0 {
                    if h.old_count != 0 {
                        return Err(reject("old start 0 with a nonempty old range".to_string()));
                    }
                    if cursor != 0 {
                        return Err(reject("hunk overlaps an earlier hunk".to_string()));
                    }
                    0
                } else {
                    (s - 1) as usize
                }
            }
            None => locate_hunk(old_lines, h).map_err(reject)?,
        };
        if start < cursor {
            return Err(reject("hunk overlaps an earlier hunk".to_string()));
        }
        let (mut want_old, mut want_new) = (0u64, 0u64);
        for line in &h.lines {
            match line {
                HunkLine::Context(_) => {
                    want_old += 1;
                    want_new += 1;
                }
                HunkLine::Remove(_) => want_old += 1,
                HunkLine::Add(_) => want_new += 1,
                HunkLine::NoNewline => {}
            }
        }
        if h.numbered && (want_old != h.old_count || want_new != h.new_count) {
            return Err(CommitError::BadPatch(format!(
                "hunk {hunk_no} of {file} holds {want_old}/{want_new} old/new lines, header says {}/{}",
                h.old_count, h.new_count
            )));
        }
        if start + want_old as usize > old_lines.len() {
            return Err(reject("hunk runs past the end of the file".to_string()));
        }
        if start == old_lines.len()
            || (want_old > 0 && start + want_old as usize == old_lines.len())
        {
            touches_eof = true;
        }
        new_lines.extend(old_lines[cursor..start].iter().cloned());
        cursor = start;
        for line in &h.lines {
            match line {
                HunkLine::Context(t) => {
                    if old_lines.get(cursor) != Some(t) {
                        return Err(reject(format!("context mismatch at line {}", cursor + 1)));
                    }
                    new_lines.push(t.clone());
                    cursor += 1;
                }
                HunkLine::Remove(t) => {
                    if old_lines.get(cursor) != Some(t) {
                        return Err(reject(format!("removal mismatch at line {}", cursor + 1)));
                    }
                    cursor += 1;
                }
                HunkLine::Add(t) => new_lines.push(t.clone()),
                HunkLine::NoNewline => {}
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

/// Locate a Codex bare-`@@` hunk: its context and removal lines must occur
/// as one window exactly once in the file.
fn locate_hunk(old_lines: &[String], hunk: &Hunk) -> Result<usize, String> {
    let seq: Vec<&str> = hunk
        .lines
        .iter()
        .filter_map(|line| match line {
            HunkLine::Context(t) | HunkLine::Remove(t) => Some(t.as_str()),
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

/// Parse a unified diff into file blocks. `diff --git` lines only separate
/// blocks; renames come from explicit `rename from`/`rename to` headers.
/// A `--- ` line starts a file block only when a `+++ ` line follows —
/// otherwise it removes a line starting with `--`.
fn parse_unified_patch(patch: &str) -> Result<Vec<PatchFile>, CommitError> {
    let bad = |msg: String| CommitError::BadPatch(msg);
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
            rename_from = Some(clean_patch_path(rest));
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("rename to ") {
            rename_to = Some(clean_patch_path(rest));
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
            let old_raw = clean_patch_path(&line[4..]);
            let new_raw = clean_patch_path(&lines[i + 1][4..]);
            i += 2;
            let old_path = if old_raw == "/dev/null" {
                None
            } else {
                Some(strip_patch_prefix(&old_raw, 'a'))
            };
            let new_path = if new_raw == "/dev/null" {
                None
            } else {
                Some(strip_patch_prefix(&new_raw, 'b'))
            };
            let label = old_path
                .as_deref()
                .or(new_path.as_deref())
                .unwrap_or("patch")
                .to_string();
            let mut hunks = Vec::new();
            while i < lines.len() && lines[i].starts_with("@@") {
                let (hunk, next) = parse_numbered_hunk(&lines, i, &label)?;
                hunks.push(hunk);
                i = next;
            }
            out.push(PatchFile {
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

/// Drop the timestamp (`\t...`) and surrounding quotes git appends to `---`
/// and `+++` paths.
fn clean_patch_path(raw: &str) -> String {
    let cut = raw.split('\t').next().unwrap_or("").trim_end();
    if cut.len() >= 2 && cut.starts_with('"') && cut.ends_with('"') {
        cut[1..cut.len() - 1].to_string()
    } else {
        cut.to_string()
    }
}

/// Drop one `a/` or `b/` prefix from a diff path, leaving other paths alone.
fn strip_patch_prefix(path: &str, prefix: char) -> String {
    let mut chars = path.chars();
    if chars.next() == Some(prefix) && chars.next() == Some('/') {
        path[2..].to_string()
    } else {
        path.to_string()
    }
}

/// Parse one `@@ -a[,b] +c[,d] @@` hunk and its body. A body line starting
/// with `---` removes a `--` line unless a `+++ ` line follows it.
fn parse_numbered_hunk(
    lines: &[&str],
    i: usize,
    label: &str,
) -> Result<(Hunk, usize), CommitError> {
    let bad = |msg: String| CommitError::BadPatch(msg);
    let header = lines[i];
    let after_first = header
        .strip_prefix("@@")
        .ok_or_else(|| bad(format!("bad hunk header in {label}: {header:?}")))?;
    let end = after_first
        .find("@@")
        .ok_or_else(|| bad(format!("bad hunk header in {label}: {header:?}")))?;
    let (old_start, old_count, _new_start, new_count) =
        parse_hunk_ranges(after_first[..end].trim(), label)?;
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
            body.push(HunkLine::Add(text.to_string()));
        } else if let Some(text) = l.strip_prefix('-') {
            body.push(HunkLine::Remove(text.to_string()));
        } else if let Some(text) = l.strip_prefix(' ') {
            body.push(HunkLine::Context(text.to_string()));
        } else if l == "\\ No newline at end of file" {
            body.push(HunkLine::NoNewline);
        } else if l.is_empty() {
            body.push(HunkLine::Context(String::new()));
        } else {
            return Err(bad(format!("bad patch line in {label}: {l:?}")));
        }
        j += 1;
    }
    Ok((
        Hunk {
            old_start: Some(old_start),
            old_count,
            new_count,
            numbered: true,
            lines: body,
        },
        j,
    ))
}

/// Parse the `-a[,b] +c[,d]` ranges of a hunk header.
fn parse_hunk_ranges(s: &str, label: &str) -> Result<(u64, u64, u64, u64), CommitError> {
    let bad = |msg: String| CommitError::BadPatch(msg);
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
    let (old_start, old_count) = parse_hunk_range(old, '-', label)?;
    let (new_start, new_count) = parse_hunk_range(new, '+', label)?;
    Ok((old_start, old_count, new_start, new_count))
}

/// Parse one `-a[,b]` range: a bare number covers one line.
fn parse_hunk_range(s: &str, sign: char, label: &str) -> Result<(u64, u64), CommitError> {
    let bad = |msg: String| CommitError::BadPatch(msg);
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

/// Parse a Codex `*** Begin Patch` block into the same file blocks. Update
/// hunks take an optional numbered header; a bare `@@` hunk is located by
/// unique context. Blank lines separate sections; an empty line inside an
/// added file or a hunk cannot be expressed (use a unified diff for those).
fn parse_codex_patch(patch: &str) -> Result<Vec<PatchFile>, CommitError> {
    let bad = |msg: String| CommitError::BadPatch(msg);
    let mut out = Vec::new();
    let mut cur_path: Option<String> = None;
    let mut cur_add = false;
    let mut cur_hunks: Vec<Hunk> = Vec::new();
    let mut cur_hunk: Option<Hunk> = None;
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
            flush_file(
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
            flush_file(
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
            flush_file(
                &mut cur_path,
                &mut cur_add,
                &mut cur_hunk,
                &mut cur_hunks,
                &mut rename_to,
                &mut out,
            );
            cur_path = Some(path.trim().to_string());
            cur_add = true;
            cur_hunk = Some(Hunk {
                old_start: Some(0),
                old_count: 0,
                new_count: 0,
                numbered: false,
                lines: Vec::new(),
            });
            continue;
        }
        if let Some(path) = line.strip_prefix("*** Delete File: ") {
            flush_file(
                &mut cur_path,
                &mut cur_add,
                &mut cur_hunk,
                &mut cur_hunks,
                &mut rename_to,
                &mut out,
            );
            let path = path.trim().to_string();
            out.push(PatchFile {
                old_path: Some(path),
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
            flush_hunk(&mut cur_hunk, &mut cur_hunks);
            let end = inner.find("@@");
            let numbered =
                end.is_some_and(|e| parse_hunk_ranges(inner[..e].trim(), "__codex__").is_ok());
            if numbered {
                let end = end.unwrap_or(0);
                let (old_start, old_count, _, new_count) =
                    parse_hunk_ranges(inner[..end].trim(), "__codex__")?;
                cur_hunk = Some(Hunk {
                    old_start: Some(old_start),
                    old_count,
                    new_count,
                    numbered: true,
                    lines: Vec::new(),
                });
            } else {
                cur_hunk = Some(Hunk {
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
            // A blank line ends the open hunk, so formatting blanks never
            // become content; an empty line inside a hunk or an added file
            // cannot be expressed (use a unified diff for those).
            flush_hunk(&mut cur_hunk, &mut cur_hunks);
            continue;
        }
        if line == "\\ No newline at end of file" {
            match cur_hunk.as_mut() {
                Some(h) => h.lines.push(HunkLine::NoNewline),
                None => return Err(bad("bad patch: content outside a hunk".to_string())),
            }
            continue;
        }
        if cur_add {
            match cur_hunk.as_mut() {
                Some(h) => {
                    if let Some(text) = line.strip_prefix('+') {
                        h.lines.push(HunkLine::Add(text.to_string()));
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
                h.lines.push(HunkLine::Add(text.to_string()));
            } else if let Some(text) = line.strip_prefix('-') {
                h.lines.push(HunkLine::Remove(text.to_string()));
            } else if let Some(text) = line.strip_prefix(' ') {
                h.lines.push(HunkLine::Context(text.to_string()));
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

/// Push the open Codex hunk, inferring its line counts for a bare `@@`.
fn flush_hunk(cur_hunk: &mut Option<Hunk>, cur_hunks: &mut Vec<Hunk>) {
    if let Some(mut h) = cur_hunk.take() {
        if !h.numbered {
            let (mut old_count, mut new_count) = (0u64, 0u64);
            for line in &h.lines {
                match line {
                    HunkLine::Context(_) => {
                        old_count += 1;
                        new_count += 1;
                    }
                    HunkLine::Remove(_) => old_count += 1,
                    HunkLine::Add(_) => new_count += 1,
                    HunkLine::NoNewline => {}
                }
            }
            h.old_count = old_count;
            h.new_count = new_count;
        }
        cur_hunks.push(h);
    }
}

/// Push the open Codex file: an add, or an update (possibly renamed by a
/// following `*** Move to:`, carried in `rename_to`).
fn flush_file(
    cur_path: &mut Option<String>,
    cur_add: &mut bool,
    cur_hunk: &mut Option<Hunk>,
    cur_hunks: &mut Vec<Hunk>,
    rename_to: &mut Option<String>,
    out: &mut Vec<PatchFile>,
) {
    flush_hunk(cur_hunk, cur_hunks);
    if let Some(path) = cur_path.take() {
        let hunks = std::mem::take(cur_hunks);
        if *cur_add {
            out.push(PatchFile {
                old_path: None,
                new_path: Some(path),
                rename_from: None,
                rename_to: rename_to.take(),
                hunks,
            });
        } else {
            out.push(PatchFile {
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

/// Deletes and move sources must name a file in the base tree. Without this
/// check git's index update drops a missing path silently and the agent never
/// learns its delete did nothing.
pub(crate) async fn require_existing(
    bare: &Path,
    parent: Option<&str>,
    deletes: &[String],
    moves: &[Move],
) -> Result<(), CommitError> {
    let git_dir = format!("--git-dir={}", bare.display());
    for path in deletes.iter().chain(moves.iter().map(|m| &m.from)) {
        let Some(parent) = parent else {
            return Err(CommitError::NotFound { path: path.clone() });
        };
        if tree_blob(&git_dir, parent, path)
            .await
            .map_err(CommitError::Internal)?
            .is_none()
        {
            return Err(CommitError::NotFound { path: path.clone() });
        }
    }
    Ok(())
}

/// `<mode> <sha>` of the blob at `path` in `rev`, or `None` when there is none.
struct TreeEntry {
    mode: String,
    kind: String,
    sha: String,
}

async fn tree_entry(git_dir: &str, rev: &str, path: &str) -> anyhow::Result<Option<TreeEntry>> {
    let listing = manifest::run_git(
        &[git_dir, "ls-tree", rev, "--", &format!(":(literal){path}")],
        &[],
        Duration::from_secs(15),
    )
    .await?;
    let mut fields = listing.split_whitespace();
    let Some(mode) = fields.next() else {
        return Ok(None);
    };
    Ok(Some(TreeEntry {
        mode: mode.to_string(),
        kind: fields.next().unwrap_or_default().to_string(),
        sha: fields.next().unwrap_or_default().to_string(),
    }))
}

async fn tree_blob(git_dir: &str, rev: &str, path: &str) -> anyhow::Result<Option<TreeEntry>> {
    match tree_entry(git_dir, rev, path).await? {
        Some(entry) if entry.kind == "blob" => Ok(Some(entry)),
        _ => Ok(None),
    }
}

/// Tree + commit objects for the changes, in a scratch index so the mirror's
/// own index (there is none) is never touched. Order: moves (re-point blobs
/// read from the parent tree), then writes, then deletes.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn build_commit(
    bare: &Path,
    parent: Option<&str>,
    author: &Author,
    message: &str,
    files: &[RawFile],
    moves: &[Move],
    deletes: &[String],
) -> anyhow::Result<String> {
    let git_dir = format!("--git-dir={}", bare.display());
    static INDEX_SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let n = INDEX_SEQ.fetch_add(1, Ordering::Relaxed);
    let index = std::env::temp_dir().join(format!(
        "outer-commit-{}-{nanos}-{n}.idx",
        std::process::id()
    ));
    let index_str = index.to_string_lossy().to_string();
    let env_index = [("GIT_INDEX_FILE", index_str.as_str())];
    let result = async {
        // A root commit starts from an empty index (the scratch file does not
        // exist yet); any other commit starts from its parent's tree.
        if let Some(parent) = parent {
            manifest::run_git(
                &[git_dir.as_str(), "read-tree", parent],
                &env_index,
                Duration::from_secs(30),
            )
            .await?;
        }
        // Moves first: read every `from` blob from the parent tree (immutable),
        // then remove all `from`s and add all `to`s in one index update, so a
        // swap or a chain of moves lands on the right blobs.
        let mut removals = String::new();
        let mut additions = String::new();
        for m in moves {
            let Some(parent) = parent else {
                anyhow::bail!("{} not found", m.from);
            };
            let entry = tree_blob(git_dir.as_str(), parent, &m.from)
                .await?
                .ok_or_else(|| anyhow::anyhow!("{} not found", m.from))?;
            // A `to` may only overwrite a path this commit already vacates:
            // another move's `from`, or a delete.
            let vacated = deletes.contains(&m.to) || moves.iter().any(|o| o.from == m.to);
            if !vacated && tree_entry(git_dir.as_str(), parent, &m.to).await?.is_some() {
                anyhow::bail!("{} already exists", m.to);
            }
            removals.push_str(&format!("0 {}\t{}\0", "0".repeat(40), m.from));
            additions.push_str(&format!("{} {}\t{}\0", entry.mode, entry.sha, m.to));
        }
        if !moves.is_empty() {
            let info = format!("{removals}{additions}");
            manifest::run_git_stdin(
                &[git_dir.as_str(), "update-index", "-z", "--index-info"],
                info.as_bytes(),
                &env_index,
                Duration::from_secs(30),
            )
            .await?;
        }
        for f in files {
            // Existing mode wins (executable bit survives); new files 644.
            // `:(literal)` keeps glob chars in names from acting as pathspec.
            let mode = match parent {
                Some(parent) => {
                    let listing = manifest::run_git(
                        &[
                            git_dir.as_str(),
                            "ls-tree",
                            parent,
                            "--",
                            &format!(":(literal){}", f.path),
                        ],
                        &[],
                        Duration::from_secs(15),
                    )
                    .await
                    .unwrap_or_default();
                    listing
                        .split_whitespace()
                        .next()
                        .unwrap_or("100644")
                        .to_string()
                }
                None => "100644".to_string(),
            };
            // Raw bytes, no filters: an upload's content is committed verbatim.
            let blob = manifest::run_git_stdin(
                &[
                    git_dir.as_str(),
                    "hash-object",
                    "-w",
                    "--stdin",
                    "--no-filters",
                ],
                &f.bytes,
                &[],
                Duration::from_secs(60),
            )
            .await?;
            let sha = String::from_utf8(blob)?.trim().to_string();
            manifest::run_git(
                &[
                    git_dir.as_str(),
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("{mode},{sha},{}", f.path),
                ],
                &env_index,
                Duration::from_secs(30),
            )
            .await?;
        }
        // Deletes last, so a moved-then-edited file is not removed after it
        // was written.
        for path in deletes {
            // Only a file in the parent's tree can be deleted; a folder is
            // deleted by naming every file under it, and a root commit has no
            // files to delete.
            let Some(parent) = parent else {
                anyhow::bail!("{path} not found");
            };
            if tree_blob(git_dir.as_str(), parent, path).await?.is_none() {
                anyhow::bail!("{path} not found");
            }
            // `--index-info` (mode 0) removes by name without stat'ing a work
            // tree: the mirror is bare, so `update-index <path>` is refused.
            let removal = format!("0 {}\t{path}\0", "0".repeat(40));
            manifest::run_git_stdin(
                &[git_dir.as_str(), "update-index", "-z", "--index-info"],
                removal.as_bytes(),
                &env_index,
                Duration::from_secs(30),
            )
            .await?;
        }
        let tree = manifest::run_git(
            &[git_dir.as_str(), "write-tree"],
            &env_index,
            Duration::from_secs(30),
        )
        .await?;
        let mut args = vec![git_dir.as_str(), "commit-tree", tree.trim()];
        if let Some(parent) = parent {
            args.push("-p");
            args.push(parent);
        }
        args.push("-m");
        args.push(message);
        let commit = manifest::run_git(&args, &author_env(author), Duration::from_secs(30)).await?;
        Ok::<_, anyhow::Error>(commit.trim().to_string())
    }
    .await;
    let _ = tokio::fs::remove_file(&index).await;
    result
}

fn author_env(author: &Author) -> [(&str, &str); 4] {
    [
        ("GIT_AUTHOR_NAME", author.name.as_str()),
        ("GIT_AUTHOR_EMAIL", author.email.as_str()),
        ("GIT_COMMITTER_NAME", author.name.as_str()),
        ("GIT_COMMITTER_EMAIL", author.email.as_str()),
    ]
}

/// Resolve a full or short sha to a commit sha. The string is validated before
/// git sees it; an unknown ref is an error.

/// Collect a directory tree into files with `/`-separated relative paths,
/// skipping `.git` anywhere and anything that is not a regular file.
pub(crate) fn collect_dir(dir: &Path) -> anyhow::Result<Vec<RawFile>> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<RawFile>) -> anyhow::Result<()> {
        let mut entries: Vec<PathBuf> = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            entries.push(entry?.path());
        }
        entries.sort();
        for path in entries {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| anyhow::anyhow!("{e:#}"))?;
            if rel.components().any(|c| c.as_os_str() == ".git") {
                continue;
            }
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.is_dir() {
                walk(root, &path, out)?;
            } else if meta.is_file() {
                let rel_str = rel
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("non-UTF-8 path {}", rel.display()))?
                    .to_string();
                // Symlink targets and `.git` already excluded; separators are
                // `/` on this platform's template trees.
                let bytes = std::fs::read(&path)?;
                out.push(RawFile {
                    path: rel_str,
                    bytes,
                    // Seeding never formats; the flag is unused here.
                });
            }
        }
        Ok(())
    }

    let mut out = Vec::new();
    walk(dir, dir, &mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::commit::platform_author;

    #[test]
    fn platform_author_is_distinct_and_valid() {
        let author = platform_author("outer.localhost");
        assert_eq!(author.name, "Outer platform");
        assert_eq!(author.email, "platform@users.noreply.outer.localhost");
        validate_author(&author).unwrap();
    }

    #[test]
    fn patch_base_paths_names_the_old_side_only() {
        // Add (no base), delete (needs the old blob), and a rename with hunks
        // (needs the source blob) in one unified patch.
        let unified = "--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+hello\n\
                        --- a/old.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-gone\n\
                        diff --git a/mv.txt b/moved.txt\nrename from mv.txt\nrename to moved.txt\n\
                        --- a/mv.txt\n+++ b/moved.txt\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(
            patch_base_paths(unified).unwrap(),
            vec!["mv.txt".to_string(), "old.txt".to_string()]
        );
        // A Codex block has no `+++` lines: update/delete need the base,
        // add does not.
        let codex = "*** Begin Patch\n*** Update File: f.txt\n@@\n-a\n+b\n\
                     *** Add File: added.txt\n+new\n*** Delete File: gone.txt\n*** End Patch\n";
        assert_eq!(
            patch_base_paths(codex).unwrap(),
            vec!["f.txt".to_string(), "gone.txt".to_string()]
        );
        // An add-only patch fetches nothing (the old bug 404ed here).
        assert!(
            patch_base_paths("--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+x\n")
                .unwrap()
                .is_empty()
        );
    }
}
