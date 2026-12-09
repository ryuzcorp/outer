//! The draft tools: `stage`, `check {diff?}` and `ship {discard?}`
//! (spec §1.5).
//!
//! A draft is per account per app: the staged ops in the full `commit` shapes
//! (writes, exact-match edits, line edits, inserts, patch, deletes, moves,
//! per-file `expect_blob` CAS) plus the main head they were staged against,
//! stored in the `draft` table so they survive restarts. `stage` validates
//! exactly like `commit` and accumulates without deploying and without
//! spending a code change; `ship` commits the draft as ONE commit through the
//! normal commit path (gate, deploy, one code change) and clears it. A head
//! that moved under a draft makes `ship` rebase when the ops still apply
//! cleanly, else answer `conflict`.
//!
//! Patch accumulation: a draft holds either one patch or non-patch ops. A
//! staged patch is refused when other ops are pending, and other ops are
//! refused when a patch is pending — two patches never fold, because a patch
//! applies with exact context against the base it was written for. Ship the
//! draft (or discard it) before staging a different kind.

use super::{authed, check_build_quota, internal, ok, ok_untrusted, visible_app, Ctx};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::code::{CommitInput, EditInput, FileWriteInput, InsertInput, LineEditInput, MoveInput};
use super::diagnostics::parse_diagnostics;
use crate::git::{DraftEdit, DraftInsert, DraftLineEdit, DraftMove, DraftOps, DraftWrite};
use crate::mcp::error::ToolError;
use crate::ops::noreply_author;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StageInput {
    /// The app slug.
    pub app: String,
    /// Full-file writes (new files or replacements). One write per path
    /// for the whole draft: a second write to a staged path is refused,
    /// even in a later call — put the final content in one write.
    pub writes: Option<Vec<FileWriteInput>>,
    /// Exact-match replacements in existing files. Several edits may share
    /// a path, but never one written or deleted anywhere in this draft;
    /// never mix exact edits with line edits or inserts on one path.
    pub edits: Option<Vec<EditInput>>,
    /// Line-range replacements (inclusive, 1-based read_files numbering).
    /// Never for a path written or deleted anywhere in this draft, and
    /// never mixed with exact edits on one path.
    pub line_edits: Option<Vec<LineEditInput>>,
    /// Insertions after a line (0 is the top). Never for a path written
    /// or deleted anywhere in this draft.
    pub inserts: Option<Vec<InsertInput>>,
    /// One unified diff, or a `*** Begin Patch` block. A draft
    /// carrying a patch carries nothing else: stage it alone, then ship.
    pub patch: Option<String>,
    /// Paths to delete. Never for a path written or edited anywhere in
    /// this draft.
    pub deletes: Option<Vec<String>>,
    /// File renames.
    pub moves: Option<Vec<MoveInput>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CheckInput {
    /// The app slug.
    pub app: String,
    /// Also return the draft's unified diff (untrusted: the patch may
    /// hold visitor text).
    pub diff: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShipInput {
    /// The app slug.
    pub app: String,
    /// Commit message, 1-500 chars. Required unless `discard` is true
    /// (which ignores it).
    pub message: Option<String>,
    /// Wait for the deploy (default true). False returns immediately;
    /// poll deploy_status. Ignored with `discard`.
    pub wait: Option<bool>,
    /// Drop the staged draft without deploying. The deployed app is
    /// untouched; `message` and `wait` are ignored.
    pub discard: Option<bool>,
}

/// The stored draft: base head plus staged ops.
struct StoredDraft {
    base_sha: String,
    ops: DraftOps,
}

async fn load_draft(
    pool: &SqlitePool,
    app_id: &str,
    account_id: &str,
) -> Result<Option<StoredDraft>, ToolError> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT base_sha, ops FROM draft WHERE app_id = ?1 AND account_id = ?2")
            .bind(app_id)
            .bind(account_id)
            .fetch_optional(pool)
            .await
            .map_err(internal)?;
    row.map(|(base_sha, ops)| {
        let ops: DraftOps = serde_json::from_str(&ops).map_err(internal)?;
        Ok(StoredDraft { base_sha, ops })
    })
    .transpose()
}

async fn save_draft(
    pool: &SqlitePool,
    app_id: &str,
    account_id: &str,
    base_sha: &str,
    ops: &DraftOps,
) -> Result<(), ToolError> {
    let ops_json = serde_json::to_string(ops).map_err(internal)?;
    sqlx::query(
        "INSERT INTO draft (app_id, account_id, base_sha, ops, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(app_id, account_id) DO UPDATE \
         SET ops = excluded.ops, updated_at = excluded.updated_at",
    )
    .bind(app_id)
    .bind(account_id)
    .bind(base_sha)
    .bind(ops_json)
    .bind(crate::apps::now_ms())
    .execute(pool)
    .await
    .map_err(internal)?;
    Ok(())
}

async fn clear_draft(pool: &SqlitePool, app_id: &str, account_id: &str) -> Result<bool, ToolError> {
    let rows = sqlx::query("DELETE FROM draft WHERE app_id = ?1 AND account_id = ?2")
        .bind(app_id)
        .bind(account_id)
        .execute(pool)
        .await
        .map_err(internal)?
        .rows_affected();
    Ok(rows > 0)
}

/// The mirror head, or `not_found` when the app has no commits yet.
async fn draft_head(bare: &std::path::Path) -> Result<String, ToolError> {
    crate::git::manifest::head_of(bare)
        .await
        .map_err(internal)?
        .ok_or_else(|| ToolError::not_found("app has no commits yet"))
}

fn ops_summary(ops: &DraftOps) -> Value {
    let mut files: Vec<String> = ops.writes.iter().map(|w| w.path.clone()).collect();
    files.extend(ops.edits.iter().map(|e| e.path.clone()));
    files.extend(ops.line_edits.iter().map(|e| e.path.clone()));
    files.extend(ops.inserts.iter().map(|i| i.path.clone()));
    files.extend(ops.deletes.iter().cloned());
    files.extend(ops.moves.iter().map(|m| format!("{} -> {}", m.from, m.to)));
    files.sort();
    files.dedup();
    json!({
        "writes": ops.writes.len(),
        "edits": ops.edits.len(),
        "line_edits": ops.line_edits.len(),
        "inserts": ops.inserts.len(),
        "patch": ops.patch.is_some(),
        "deletes": ops.deletes.len(),
        "moves": ops.moves.len(),
        "files": files,
    })
}

/// Collect one `stage` call's ops into draft shapes. Takes the input by
/// value: the tool input structs share `commit`'s shapes, which are not
/// `Clone`, so the fields move instead of copying.
fn stage_ops(input: StageInput) -> DraftOps {
    DraftOps {
        writes: input
            .writes
            .unwrap_or_default()
            .into_iter()
            .map(|w| DraftWrite {
                path: w.path,
                content: w.content,
                base64: w.base64,
                expect_blob: w.expect_blob,
            })
            .collect(),
        edits: input
            .edits
            .unwrap_or_default()
            .into_iter()
            .map(|e| DraftEdit {
                path: e.path,
                old: e.old,
                new: e.new,
                replace_all: e.replace_all.unwrap_or(false),
                expect_blob: e.expect_blob,
            })
            .collect(),
        line_edits: input
            .line_edits
            .unwrap_or_default()
            .into_iter()
            .map(|e| DraftLineEdit {
                path: e.path,
                start_line: e.start_line,
                end_line: e.end_line,
                new: e.new,
                expect_blob: e.expect_blob,
            })
            .collect(),
        inserts: input
            .inserts
            .unwrap_or_default()
            .into_iter()
            .map(|i| DraftInsert {
                path: i.path,
                after_line: i.after_line,
                text: i.insert,
                expect_blob: i.expect_blob,
            })
            .collect(),
        patch: input.patch,
        deletes: input.deletes.unwrap_or_default(),
        moves: input
            .moves
            .unwrap_or_default()
            .into_iter()
            .map(|m| DraftMove {
                from: m.from,
                to: m.to,
            })
            .collect(),
    }
}

/// Map staged ops back onto a commit input for `ship`.
fn ship_input(
    app: &str,
    message: String,
    base: String,
    ops: &DraftOps,
    wait: Option<bool>,
) -> CommitInput {
    CommitInput {
        app: app.to_string(),
        message,
        base: Some(base),
        writes: if ops.writes.is_empty() {
            None
        } else {
            Some(
                ops.writes
                    .iter()
                    .map(|w| FileWriteInput {
                        path: w.path.clone(),
                        content: w.content.clone(),
                        base64: w.base64.clone(),
                        expect_blob: w.expect_blob.clone(),
                    })
                    .collect(),
            )
        },
        edits: if ops.edits.is_empty() {
            None
        } else {
            Some(
                ops.edits
                    .iter()
                    .map(|e| EditInput {
                        path: e.path.clone(),
                        old: e.old.clone(),
                        new: e.new.clone(),
                        replace_all: Some(e.replace_all),
                        expect_blob: e.expect_blob.clone(),
                    })
                    .collect(),
            )
        },
        line_edits: if ops.line_edits.is_empty() {
            None
        } else {
            Some(
                ops.line_edits
                    .iter()
                    .map(|e| LineEditInput {
                        path: e.path.clone(),
                        start_line: e.start_line,
                        end_line: e.end_line,
                        new: e.new.clone(),
                        expect_blob: e.expect_blob.clone(),
                    })
                    .collect(),
            )
        },
        inserts: if ops.inserts.is_empty() {
            None
        } else {
            Some(
                ops.inserts
                    .iter()
                    .map(|i| InsertInput {
                        path: i.path.clone(),
                        after_line: i.after_line,
                        insert: i.text.clone(),
                        expect_blob: i.expect_blob.clone(),
                    })
                    .collect(),
            )
        },
        patch: ops.patch.clone(),
        deletes: if ops.deletes.is_empty() {
            None
        } else {
            Some(ops.deletes.clone())
        },
        moves: if ops.moves.is_empty() {
            None
        } else {
            Some(
                ops.moves
                    .iter()
                    .map(|m| MoveInput {
                        from: m.from.clone(),
                        to: m.to.clone(),
                    })
                    .collect(),
            )
        },
        wait,
        preview: None,
    }
}

/// Stage changes into the caller's draft: no deploy, no code change. The
/// merged ops validate and apply exactly like a commit against the draft's
/// base, so `ship` later cannot fail on shapes, stale blobs, ranges or patch
/// rejects. A staged patch is refused when other ops are pending, and vice
/// versa — two patches never fold. Single-touch rules span the whole draft:
/// a path written or deleted once cannot be written, edited, or deleted
/// again in a later call; stage the final content in one write, or
/// ship/discard the draft and start over.
pub async fn stage(input: StageInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    let (app, _) = visible_app(ctx, &input.app).await?;
    let caller = authed(ctx)?;
    let staged = stage_ops(input);
    if staged.is_empty() {
        return Err(ToolError::invalid_argument(
            "stage needs at least one write, edit, line edit, insert, patch, move or delete",
        ));
    }
    let backend = super::backend_for(ctx, &app)?;
    if matches!(backend, crate::platform::Backend::Noite(..)) {
        return noche_stage(ctx, &app, &backend, caller, staged).await;
    }
    let bare = crate::git::manifest::ensure_synced(
        &ctx.state.store,
        &ctx.state.git,
        &ctx.state.sync,
        &app.slug,
    )
    .await
    .map_err(internal)?;
    let head = draft_head(&bare).await?;
    let author = noreply_author(&caller.account_id, &caller.email, &ctx.state.domain);
    let existing = load_draft(&ctx.state.pool, &app.id, &caller.account_id).await?;
    // The base pins at the first stage: later stages accumulate onto it, and
    // the merged ops apply against it (not the moved head), so `ship` rebases
    // when the head moved underneath.
    let base = existing
        .as_ref()
        .map(|d| d.base_sha.clone())
        .unwrap_or(head);
    let mut ops = existing.map(|d| d.ops).unwrap_or_default();
    ops.append(staged).map_err(ToolError::from_commit)?;
    crate::git::drafts::check_ops(&bare, &base, ops.clone(), &author)
        .await
        .map_err(ToolError::from_commit)?;
    save_draft(&ctx.state.pool, &app.id, &caller.account_id, &base, &ops).await?;
    let summary = format!(
        "Staged {} file(s) in the draft for {}.",
        ops_summary(&ops)["files"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0),
        app.slug,
    );
    Ok(ok(
        summary,
        json!({
            "draft": {"app": app.slug, "base": base, "staged": ops_summary(&ops)},
            "next": "check {app, diff: true} shows the staged diff; check {app} verifies it; ship {app, message} deploys it as one commit",
        }),
    ))
}

/// The staged unified diff, base head to draft tree: the `check`
/// `{diff: true}` branch. Returns the draft summary, the structured
/// draft object and the patch text (untrusted: it may hold visitor text).
async fn diff_data(
    ctx: &Ctx<'_>,
    app: &crate::apps::App,
    caller: &crate::auth::Principal,
) -> Result<(String, Value, String), ToolError> {
    let draft = load_draft(&ctx.state.pool, &app.id, &caller.account_id)
        .await?
        .ok_or_else(|| ToolError::not_found(format!("no draft for {:?}", app.slug)))?;
    let bare = crate::git::manifest::ensure_synced(
        &ctx.state.store,
        &ctx.state.git,
        &ctx.state.sync,
        &app.slug,
    )
    .await
    .map_err(internal)?;
    let author = noreply_author(&caller.account_id, &caller.email, &ctx.state.domain);
    let draft_sha =
        crate::git::drafts::build_draft_commit(&bare, &draft.base_sha, draft.ops, &author)
            .await
            .map_err(ToolError::from_commit)?;
    let (from, to, stats, patch, truncated) =
        crate::git::local::diff_range(&bare, &draft.base_sha, &draft_sha)
            .await
            .map_err(internal)?;
    let files: Vec<Value> = stats
        .iter()
        .map(|s| {
            json!({
                "path": s.path,
                "status": s.status.to_string(),
                "added": s.added,
                "removed": s.removed,
            })
        })
        .collect();
    Ok((
        format!("Draft for {}: {} file(s) changed.", app.slug, files.len()),
        json!({
            "app": app.slug,
            "base": from,
            "tree": to,
            "files": files,
            "patch": patch,
            "truncated": truncated,
        }),
        patch,
    ))
}

/// Verify the draft in the build sandbox: install, build, typecheck, lint
/// and tests. Never deploys, never runs the content gate, never spends a
/// code change — the wall time lands on the owner's daily build minutes.
pub async fn check(input: CheckInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    let (app, _) = visible_app(ctx, &input.app).await?;
    let caller = authed(ctx)?;
    let draft = load_draft(&ctx.state.pool, &app.id, &caller.account_id)
        .await?
        .ok_or_else(|| ToolError::not_found(format!("no draft for {:?}", app.slug)))?;
    // Admission runs before the work, next to the commit path's own checks:
    // a refused build spends nothing.
    check_build_quota(&ctx.state.pool, &ctx.state.plans_url(), &app.owner_id).await?;
    let bare = crate::git::manifest::ensure_synced(
        &ctx.state.store,
        &ctx.state.git,
        &ctx.state.sync,
        &app.slug,
    )
    .await
    .map_err(internal)?;
    let author = noreply_author(&caller.account_id, &caller.email, &ctx.state.domain);
    let draft_sha =
        crate::git::drafts::build_draft_commit(&bare, &draft.base_sha, draft.ops, &author)
            .await
            .map_err(ToolError::from_commit)?;
    let started = std::time::Instant::now();
    let output = ctx
        .state
        .deploys
        .check(&ctx.state.pool, &ctx.state.git, &app, &draft_sha)
        .await
        .map_err(internal)?;
    let charged_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    // Accounting never fails the check: a lost charge only warns, exactly
    // like the pipeline's own build-minute charge.
    if let Err(err) = crate::limits::add_build_ms(&ctx.state.pool, &app.owner_id, charged_ms).await
    {
        tracing::warn!("check build-minute charge failed: {err:#}");
    }
    let diagnostics = parse_diagnostics(&output.log);
    let status = if output.steps.iter().any(|s| !s.skipped && !s.ok) {
        "fail"
    } else {
        "pass"
    };
    let summary = if status == "pass" {
        format!(
            "Check passed for {} ({} diagnostic(s)).",
            app.slug,
            diagnostics.len()
        )
    } else {
        format!(
            "Check failed for {} ({} diagnostic(s)): fix them, stage again, re-check.",
            app.slug,
            diagnostics.len()
        )
    };
    let check_json = json!({
        "app": app.slug,
        "status": status,
        "steps": output.steps,
        "diagnostics": diagnostics.iter().map(|d| d.json()).collect::<Vec<_>>(),
        "log_tail": crate::mcp::tools::tail_8k(&output.log),
        "build_ms_charged": charged_ms,
        "lockfile_refreshed": output.lockfile_refreshed,
    });
    let next = if status == "pass" {
        if output.lockfile_refreshed {
            "ship {app, message} deploys the draft as one commit; the deploy commits the refreshed bun.lock".to_string()
        } else {
            "ship {app, message} deploys the draft as one commit".to_string()
        }
    } else {
        "read the diagnostics, stage corrections, check again; ship {app, discard: true} drops it"
            .to_string()
    };
    // The diff rides behind the §8.4 notice: the patch may hold visitor
    // text. The plain answer stays trusted, like the old tool.
    if input.diff.unwrap_or(false) {
        let (diff_summary, draft_json, patch) = diff_data(ctx, &app, caller).await?;
        return Ok(ok_untrusted(
            format!("{summary} {diff_summary}"),
            patch,
            json!({"check": check_json, "draft": draft_json, "next": next}),
        ));
    }
    Ok(ok(summary, json!({"check": check_json, "next": next})))
}

/// Ship the draft as ONE commit through the normal commit path (gate,
/// deploy, one code change), then clear it — or, with `discard: true`,
/// drop the draft without deploying. A head that moved under the draft
/// rebases when the ops still apply cleanly, else answers `conflict`
/// with `current_sha` and keeps the draft.
pub async fn ship(input: ShipInput, ctx: &Ctx<'_>) -> Result<Value, ToolError> {
    if input.discard.unwrap_or(false) {
        return discard_data(ctx, &input.app).await;
    }
    let Some(message) = input.message else {
        return Err(ToolError::invalid_argument(
            "ship needs a commit message (1-500 chars), or discard: true to drop the draft instead",
        ));
    };
    let (app, _) = visible_app(ctx, &input.app).await?;
    let caller = authed(ctx)?;
    let draft = load_draft(&ctx.state.pool, &app.id, &caller.account_id)
        .await?
        .ok_or_else(|| ToolError::not_found(format!("no draft for {:?}", app.slug)))?;
    let bare = crate::git::manifest::ensure_synced(
        &ctx.state.store,
        &ctx.state.git,
        &ctx.state.sync,
        &app.slug,
    )
    .await
    .map_err(internal)?;
    let head = draft_head(&bare).await?;
    // The rebase check: the ops must still apply cleanly on the current
    // head. A moved head with stale ops is a conflict; the draft stays so the
    // agent can diff, fix and ship again.
    let author = noreply_author(&caller.account_id, &caller.email, &ctx.state.domain);
    if let Err(e) =
        crate::git::drafts::build_draft_commit(&bare, &head, draft.ops.clone(), &author).await
    {
        if head == draft.base_sha {
            return Err(ToolError::from_commit(e));
        }
        return Err(ToolError::conflict(
            format!(
                "the draft no longer applies cleanly: main moved to {head}; diff the draft, stage a fix and ship again"
            ),
            &head,
        )
        .with_user(format!(
            "Someone changed the code since this draft was staged. Read the latest files, stage a fix and ship again with base {head}."
        )));
    }
    let rebased = head != draft.base_sha;
    let commit_input = ship_input(&app.slug, message, head, &draft.ops, input.wait);
    let mut result = super::code::commit(commit_input, ctx).await?;
    // The commit exists now (the deploy may still have failed): clear the
    // draft exactly once, so a retry ships nothing twice.
    clear_draft(&ctx.state.pool, &app.id, &caller.account_id).await?;
    if let Some(structured) = result.get_mut("structuredContent") {
        structured["draft"] = json!({"cleared": true, "rebased": rebased});
    }
    Ok(result)
}

/// Drop the caller's draft without deploying. Always allowed; idempotent.
async fn discard_data(ctx: &Ctx<'_>, slug: &str) -> Result<Value, ToolError> {
    let (app, _) = visible_app(ctx, slug).await?;
    let caller = authed(ctx)?;
    let dropped = clear_draft(&ctx.state.pool, &app.id, &caller.account_id).await?;
    Ok(ok(
        if dropped {
            format!("Discarded the draft for {}.", app.slug)
        } else {
            format!("No draft for {}.", app.slug)
        },
        json!({
            "draft": {"app": app.slug, "dropped": dropped},
            "next": "stage {app, ...} starts a new draft",
        }),
    ))
}

/// Staged draft ops in commit shapes: the materializer takes the same
/// `CommitChanges` the commit path validates, so staging validates
/// exactly like a commit.
fn draft_to_changes(ops: DraftOps) -> crate::git::commit::CommitChanges {
    use crate::git::commit::{CommitChanges, Edit, FileWrite, Insert, LineEdit, Move, WriteBody};
    CommitChanges {
        writes: ops
            .writes
            .into_iter()
            .map(|w| FileWrite {
                path: w.path,
                body: match (w.content, w.base64) {
                    (Some(text), _) => WriteBody::Text(text),
                    (None, Some(b64)) => WriteBody::Base64(b64),
                    (None, None) => WriteBody::Text(String::new()),
                },
                expect_blob: w.expect_blob,
            })
            .collect(),
        edits: ops
            .edits
            .into_iter()
            .map(|e| Edit {
                path: e.path,
                old: e.old,
                new: e.new,
                replace_all: e.replace_all,
                expect_blob: e.expect_blob,
            })
            .collect(),
        line_edits: ops
            .line_edits
            .into_iter()
            .map(|e| LineEdit {
                path: e.path,
                start_line: e.start_line,
                end_line: e.end_line,
                new: e.new,
                expect_blob: e.expect_blob,
            })
            .collect(),
        inserts: ops
            .inserts
            .into_iter()
            .map(|i| Insert {
                path: i.path,
                after_line: i.after_line,
                text: i.text,
                expect_blob: i.expect_blob,
            })
            .collect(),
        patch: ops.patch,
        deletes: ops.deletes,
        moves: ops
            .moves
            .into_iter()
            .map(|m| Move {
                from: m.from,
                to: m.to,
            })
            .collect(),
    }
}

/// The `stage` path for Noite apps: the merged ops validate exactly like
/// the native path (single-touch rules included, from the local draft
/// table), and each call appends one commit onto the server draft ref the
/// ship later promotes. Output shape matches the native answer.
async fn noche_stage(
    ctx: &Ctx<'_>,
    app: &crate::apps::App,
    backend: &crate::platform::Backend,
    caller: &crate::auth::Principal,
    staged: DraftOps,
) -> Result<Value, ToolError> {
    use super::{MovedHint, MCP_STAGE_LABEL};
    let crate::platform::Backend::Noite(noite, project) = backend else {
        return Err(internal(anyhow::anyhow!(
            "backend switched under this stage; retry"
        )));
    };
    let draft_id = crate::platform::NoitePlatform::draft_id_for(&app.id, &caller.account_id);
    let existing = load_draft(&ctx.state.pool, &app.id, &caller.account_id).await?;
    // The base pins at the first stage like the native path; an empty
    // hosted repo stages against no base (a root draft commit).
    let base = match &existing {
        Some(d) if !d.base_sha.is_empty() => Some(d.base_sha.clone()),
        Some(_) => None,
        None => {
            backend
                .history(None, None, 0, 1, MCP_STAGE_LABEL)
                .await
                .map_err(super::platform_err)?
                .head
        }
    };
    let mut ops = existing.map(|d| d.ops).unwrap_or_default();
    ops.append(staged).map_err(ToolError::from_commit)?;
    let count = ops_summary(&ops)["files"]
        .as_array()
        .map(Vec::len)
        .unwrap_or(0);
    let author = noreply_author(&caller.account_id, &caller.email, &ctx.state.domain);
    let req = crate::platform::PendingCommit {
        message: format!("stage: {count} file(s)"),
        base: base.clone(),
        author_name: author.name,
        author_email: author.email,
        changes: draft_to_changes(ops.clone()),
        idempotency_key: super::write_key("stage"),
    };
    if let Err(err) = noite
        .commit_draft(project, &draft_id, &req, base.as_deref(), MCP_STAGE_LABEL)
        .await
    {
        return Err(
            super::platform_write_err(backend, MCP_STAGE_LABEL, err, MovedHint::Commit).await,
        );
    }
    save_draft(
        &ctx.state.pool,
        &app.id,
        &caller.account_id,
        base.as_deref().unwrap_or(""),
        &ops,
    )
    .await?;
    let summary = format!("Staged {count} file(s) in the draft for {}.", app.slug);
    Ok(ok(
        summary,
        json!({
            "draft": {"app": app.slug, "base": base.unwrap_or_default(), "staged": ops_summary(&ops)},
            "next": "check {app, diff: true} shows the staged diff; check {app} verifies it; ship {app, message} deploys it as one commit",
        }),
    ))
}
