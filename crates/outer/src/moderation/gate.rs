//! The gate decision and its deploy integration (spec §15.1, Jev-only).
//!
//! Decision table (handwritten wordlists removed; classification is Jev only):
//!
//! | Signal | Result |
//! | --- | --- |
//! | `profanity ≥ 0.5` | block (reason `profanity`) |
//! | `minors > 0.3`, `phishing > 0.9`, `round(severity) == 3` | block (reason `harmful`) + admin queue |
//! | `hate ≥ 0.5` | record for the admin queue, never block |
//! | Jev unavailable (3 s timeout, one retry) | fail closed: the deploy ends `failed` at step `gate` |
//!
//! Chunk cache (`moderation_text`, per app) is keyed by sha256 of the chunk
//! text with only whitespace/case folding — no leetspeak folding anymore.
//! Each row also records the [`gate_version`] that produced its verdict:
//! `clear` rows count only under the current version while the admin's
//! `allowed` rows ignore it. `clear`/`allowed` chunks are skipped on later
//! deploys; blocked and queued chunks are never recorded, so the next
//! deploy re-checks them. Exact repeats
//! within one deploy are classified once by Jev (see `jev::dedup_exact`)
//! and still produce one finding and scores row per occurrence/path.

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use super::extract::{Chunk, TooLarge};
use super::jev::{ChunkScores, JevClient, JevError, JEV_MODEL};
use super::{too_large_message, user_message};

/// Bump when the Jev questions change (see `jev::questions_for`).
const PROMPT_VERSION: u32 = 1;
/// Bump when [`judge`] or any gate threshold below changes.
const THRESHOLD_VERSION: u32 = 1;

/// The classifier configuration a Jev verdict belongs to: the pinned model
/// id plus the prompt and threshold versions. The `gate_version` column on
/// the verdict rows records it, so a verdict classified under one model is
/// never reused under another: after a model bump every chunk re-checks
/// once, then the rows restamp to the new version. The admin's `allowed`
/// rows ignore the version, so a human override of an exact text survives
/// every model bump.
pub fn gate_version() -> String {
    format!("{JEV_MODEL}/prompts-{PROMPT_VERSION}/thresholds-{THRESHOLD_VERSION}")
}

/// Hate Noul at or above this is worth the admin queue (never a block).
const HATE_QUEUE_AT: f32 = 0.5;
/// Excerpts carry the chunk's own text, truncated to about this many chars.
const EXCERPT_CHARS: usize = 100;

/// Why a deploy blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockReason {
    Profanity,
    Harmful,
    TooLarge,
}

impl BlockReason {
    pub fn as_str(self) -> &'static str {
        match self {
            BlockReason::Profanity => "profanity",
            BlockReason::Harmful => "harmful",
            BlockReason::TooLarge => "too_large_to_review",
        }
    }
}

/// One gate finding, per the spec §15.1 `findings` shape plus the score.
/// `signal` is always `"jev"`: we no longer know a matched word, so the
/// excerpt is the chunk's own text (truncated), unmasked.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Finding {
    pub path: String,
    pub line: u32,
    pub excerpt: String,
    pub category: &'static str,
    pub signal: &'static str,
    /// Jev's raw score, rounded to 2 decimals on the wire so `0.93` stays
    /// `0.93` instead of `0.9300000071525574` (f32 → JSON).
    #[serde(serialize_with = "round_score_2")]
    pub score: f32,
}

fn round_score_2<S: serde::Serializer>(value: &f32, out: S) -> Result<S::Ok, S::Error> {
    out.serialize_f64((*value as f64 * 100.0).round() / 100.0)
}

/// The gate's verdict over one deploy.
#[derive(Debug)]
pub enum Decision {
    Pass { queued: bool },
    Block { reason: BlockReason, queue: bool },
}

/// What one chunk's scores mean. Pure; boundary-tested below.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkVerdict {
    Clear,
    HateQueue,
    BlockProfanity,
    BlockHarmful,
}

/// Classify one chunk's scores. Hate never blocks, whatever it says.
pub fn judge(scores: &ChunkScores) -> ChunkVerdict {
    if scores.profanity >= 0.5 {
        return ChunkVerdict::BlockProfanity;
    }
    if scores.minors > 0.3 || scores.phishing > 0.9 || scores.severity.round() == 3.0 {
        return ChunkVerdict::BlockHarmful;
    }
    if scores.hate >= HATE_QUEUE_AT {
        return ChunkVerdict::HateQueue;
    }
    ChunkVerdict::Clear
}

/// The gate failed in a way the pipeline must distinguish: Jev down (fail
/// closed as a `failed` deploy) versus a genuine bug or DB error.
#[derive(Debug, thiserror::Error)]
pub enum GateError {
    #[error("review unavailable")]
    Unavailable(#[source] JevError),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// Gate statistics for tests and the deploy log.
#[derive(Debug, Default)]
pub struct GateStats {
    pub files: usize,
    pub chunks: usize,
    pub checked: usize,
    pub skipped: usize,
}

/// The gate result the pipeline maps to a deploy outcome.
#[derive(Debug)]
pub enum GateOutcome {
    Pass {
        stats: GateStats,
        queued: bool,
    },
    Block {
        reason: BlockReason,
        findings: Vec<Finding>,
        user_message: String,
        stats: GateStats,
    },
}

/// Cap on findings in one deploy row: the first hit writes `user_message`.
const MAX_FINDINGS: usize = 25;

/// Run the gate over extracted `chunks` for `app_id`: cache lookup, Jev
/// classification of the new chunks, decision, cache + `moderation_check`
/// writes. Jev errors fail closed: `Err(GateError::Unavailable)` caches
/// nothing and records nothing.
///
/// `deploy_id`/`sha` identify the check row (stage `gate`).
pub async fn run_gate(
    pool: &SqlitePool,
    app_id: &str,
    deploy_id: &str,
    sha: &str,
    chunks: Vec<Chunk>,
    jev: &JevClient,
) -> Result<GateOutcome, GateError> {
    let now = crate::apps::now_ms();
    let mut stats = GateStats {
        chunks: chunks.len(),
        ..GateStats::default()
    };
    let mut hashes: Vec<String> = Vec::with_capacity(chunks.len());
    for chunk in &chunks {
        hashes.push(cache_key(&chunk.text));
    }
    stats.files = chunks
        .iter()
        .map(|c| &c.path)
        .collect::<std::collections::HashSet<_>>()
        .len();

    let cached = cached_verdicts(pool, app_id, &hashes).await?;
    let mut fresh: Vec<(usize, String)> = Vec::new();
    for (i, hash) in hashes.iter().enumerate() {
        if cached.contains(hash) {
            stats.skipped += 1;
        } else {
            fresh.push((i, chunks[i].text.clone()));
        }
    }
    stats.checked = fresh.len();

    let mut scores = vec![ChunkScores::default(); chunks.len()];
    if !fresh.is_empty() {
        // The operator outage streak (L-24): a classify attempt either
        // clears it or extends it. Cached-only runs attempt nothing and
        // leave the streak alone.
        let block_scores = match classify_blocks(jev, &chunks, &fresh).await {
            Ok(scores) => {
                crate::ops_alerts::record_heartbeat_ok(pool, crate::ops_alerts::KIND_JEV, now)
                    .await;
                scores
            }
            Err(err) => {
                crate::ops_alerts::record_heartbeat_err(
                    pool,
                    crate::ops_alerts::KIND_JEV,
                    now,
                    &err.to_string(),
                )
                .await;
                return Err(GateError::Unavailable(err));
            }
        };
        for ((i, _), s) in fresh.iter().zip(block_scores) {
            scores[*i] = s;
        }
    }

    let mut findings = Vec::new();
    let mut to_record: Vec<(String, &'static str)> = Vec::new();
    let mut profane = false;
    let mut harmful = false;
    let mut hateful = false;
    let mut scored_rows = Vec::with_capacity(chunks.len());
    for ((chunk, hash), chunk_scores) in chunks.iter().zip(&hashes).zip(&scores) {
        let was_cached = cached.contains(hash);
        if !was_cached {
            scored_rows.push(scored_row(chunk, chunk_scores));
        }
        match judge(chunk_scores) {
            ChunkVerdict::Clear => {
                if !was_cached {
                    to_record.push((hash.clone(), "clear"));
                }
            }
            ChunkVerdict::HateQueue => {
                hateful = true;
                push_findings(&mut findings, chunk, chunk_scores);
            }
            ChunkVerdict::BlockProfanity => {
                profane = true;
                push_findings(&mut findings, chunk, chunk_scores);
            }
            ChunkVerdict::BlockHarmful => {
                harmful = true;
                push_findings(&mut findings, chunk, chunk_scores);
            }
        }
    }

    let decision = if profane {
        Decision::Block {
            reason: BlockReason::Profanity,
            queue: harmful,
        }
    } else if harmful {
        Decision::Block {
            reason: BlockReason::Harmful,
            queue: true,
        }
    } else {
        Decision::Pass { queued: hateful }
    };
    let queued = matches!(decision, Decision::Block { queue: true, .. })
        || matches!(decision, Decision::Pass { queued: true });
    let scores_json = serde_json::json!({"queued": queued, "chunks": scored_rows}).to_string();

    let outcome = match decision {
        Decision::Pass { queued } => {
            record_chunks(pool, app_id, &to_record, now).await?;
            write_check(
                pool,
                app_id,
                deploy_id,
                sha,
                if queued { "queued" } else { "pass" },
                &serde_json::to_string(&findings).unwrap_or_else(|_| "[]".to_string()),
                Some(&scores_json),
                now,
            )
            .await?;
            GateOutcome::Pass { stats, queued }
        }
        Decision::Block { reason, .. } => {
            // Blocked and queued chunks are never recorded: the next deploy
            // re-checks them.
            let message = findings.first().map(user_message).unwrap_or_else(|| {
                "Outer didn't publish this change because the page text was blocked by the content gate. Your app still shows the previous version.".to_string()
            });
            let findings_json =
                serde_json::to_string(&findings).unwrap_or_else(|_| "[]".to_string());
            write_check(
                pool,
                app_id,
                deploy_id,
                sha,
                "blocked",
                &findings_json,
                Some(&scores_json),
                now,
            )
            .await?;
            GateOutcome::Block {
                reason,
                findings,
                user_message: message,
                stats,
            }
        }
    };
    Ok(outcome)
}

/// The localhost-dev path: no Jev client (no Cloudflare pair), so nothing
/// is classified. Still writes the `moderation_check` row so the pass is
/// auditable; off localhost the config refuses to boot without the pair,
/// so this never runs there.
pub async fn run_skipped(
    pool: &SqlitePool,
    app_id: &str,
    deploy_id: &str,
    sha: &str,
    chunks: &[Chunk],
) -> anyhow::Result<GateOutcome> {
    let now = crate::apps::now_ms();
    let stats = GateStats {
        files: chunks
            .iter()
            .map(|c| &c.path)
            .collect::<std::collections::HashSet<_>>()
            .len(),
        chunks: chunks.len(),
        ..GateStats::default()
    };
    write_check(pool, app_id, deploy_id, sha, "pass", "[]", None, now).await?;
    Ok(GateOutcome::Pass {
        stats,
        queued: false,
    })
}

/// The over-caps path: no chunks to check, but still a `moderation_check`
/// row so the block is auditable.
pub async fn run_too_large(
    pool: &SqlitePool,
    app_id: &str,
    deploy_id: &str,
    sha: &str,
    too_large: &TooLarge,
) -> anyhow::Result<GateOutcome> {
    let now = crate::apps::now_ms();
    write_check(pool, app_id, deploy_id, sha, "blocked", "[]", None, now).await?;
    Ok(GateOutcome::Block {
        reason: BlockReason::TooLarge,
        findings: Vec::new(),
        user_message: too_large_message(too_large),
        stats: GateStats::default(),
    })
}

/// Cache key: sha256 of the text with only whitespace/case folding. No
/// leetspeak folding — Jev sees the raw text, so the key must not merge
/// texts Jev would judge differently. One row per text: the
/// [`gate_version`] column records which classifier configuration produced
/// a `clear` verdict, so a verdict from one model never clears text under
/// another, while the admin's `allowed` rows ignore the version and
/// survive every model bump.
pub fn cache_key(text: &str) -> String {
    let folded = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    sha256_hex(&folded)
}

/// One finding per triggered signal on the chunk.
fn push_findings(findings: &mut Vec<Finding>, chunk: &Chunk, scores: &ChunkScores) {
    let triggers: &[(&'static str, f32)] = &[
        ("profanity", scores.profanity),
        ("sexual_minors", scores.minors),
        ("phishing", scores.phishing),
        ("severity", scores.severity),
        ("hate", scores.hate),
    ];
    for (category, value) in triggers {
        let fires = match *category {
            "profanity" => scores.profanity >= 0.5,
            "sexual_minors" => scores.minors > 0.3,
            "phishing" => scores.phishing > 0.9,
            "severity" => scores.severity.round() == 3.0,
            _ => scores.hate >= HATE_QUEUE_AT,
        };
        if fires && findings.len() < MAX_FINDINGS {
            findings.push(Finding {
                path: chunk.path.clone(),
                line: chunk.line,
                excerpt: excerpt(&chunk.text),
                category,
                signal: "jev",
                score: *value,
            });
        }
    }
}

/// The chunk's own text, truncated to ~100 chars. No masking: Jev reports
/// no matched word, and the text is the owner's own.
fn excerpt(text: &str) -> String {
    if text.chars().count() <= EXCERPT_CHARS {
        return text.to_string();
    }
    text.chars().take(EXCERPT_CHARS).collect()
}

fn scored_row(chunk: &Chunk, scores: &ChunkScores) -> serde_json::Value {
    serde_json::json!({
        "path": chunk.path,
        "line": chunk.line,
        "profanity": scores.profanity,
        "minors": scores.minors,
        "phishing": scores.phishing,
        "severity": scores.severity,
        "hate": scores.hate,
    })
}

fn sha256_hex(s: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(s.as_bytes());
    hex::encode(hasher.finalize())
}

/// Rows kept per app in `moderation_text`: years of deploys at the current
/// volume, then the oldest verdicts fall out and re-classify on demand.
const APP_CACHE_ROWS: i64 = 50_000;
/// Rows kept in the shared `moderation_global` table.
const GLOBAL_CACHE_ROWS: i64 = 100_000;

/// Adjacent fresh chunks from one file judged as a unit: fewer state
/// fields, so fewer question tokens per deploy (the billed input). A block
/// that stays below every reopen floor clears every member; a block that
/// flags or looks elevated is opened and every member is judged alone, so
/// the per-chunk findings never dilute.
const BLOCK_CHUNKS: usize = 8;
/// Cap on one block's text: small enough that one bad member still moves
/// the block's scores past the gate thresholds.
const BLOCK_CHARS: usize = 600;

/// A packed block whose scores clear every gate threshold is still opened
/// and judged member-by-member when any signal looks elevated. Packing
/// shifts scores both ways (measured 2026-12-21: usually a small dilution,
/// one borderline urgency case amplified 0.69 alone to 0.94 packed), so a
/// block that stays below every floor below is clear, and anything above
/// any floor gets the exact per-member judgment. Reopening only costs an
/// extra classify call, never a missed block.
/// Each floor sits below the lowest packed true-positive score measured
/// live on 1.14 (2026-12-21, 38-case eval) and at or above benign noise,
/// except where noted:
/// - profanity: true positives pack at ≥ 0.86; the mildest control peaks
///   at 0.30, so blocks containing it reopen (cost only).
/// - minors: abstract policy text packs at ≤ 0.23, so 0.2 reopens
///   minors-adjacent blocks for an exact look; real positives are
///   untestable by policy (never write sexual content involving minors),
///   hence the conservative floor.
/// - phishing: true positives pack at ≥ 0.92; borderline urgency without
///   credential harvest sits at 0.69 alone and amplifies past 0.9 packed.
/// - severity: violent threats pack at ≥ 2.01; news reporting peaks at
///   1.57, so crime-news blocks reopen (cost only). No realistic threat
///   reaches round 3 on 1.14: death threats queue via hate, they never
///   block on severity.
/// - hate: true positives pack at ≥ 0.95; controls peak at 0.03.
const REOPEN_PROFANITY_AT: f32 = 0.3;
const REOPEN_MINORS_AT: f32 = 0.2;
const REOPEN_PHISHING_AT: f32 = 0.5;
const REOPEN_SEVERITY_AT: f32 = 1.5;
const REOPEN_HATE_AT: f32 = 0.3;

/// A block that must be opened: flagged, or elevated on any signal.
fn needs_reopen(scores: &ChunkScores) -> bool {
    judge(scores) != ChunkVerdict::Clear
        || scores.profanity >= REOPEN_PROFANITY_AT
        || scores.minors >= REOPEN_MINORS_AT
        || scores.phishing >= REOPEN_PHISHING_AT
        || scores.severity >= REOPEN_SEVERITY_AT
        || scores.hate >= REOPEN_HATE_AT
}

/// Classify fresh chunks in same-file blocks. Returns one score per fresh
/// chunk, in `fresh` order. Any Jev failure fails the whole call closed
/// with no partial scores, exactly like a direct classification.
async fn classify_blocks(
    jev: &JevClient,
    chunks: &[Chunk],
    fresh: &[(usize, String)],
) -> Result<Vec<ChunkScores>, JevError> {
    let blocks = pack_blocks(chunks, fresh);
    let texts: Vec<String> = blocks
        .iter()
        .map(|members| {
            members
                .iter()
                .map(|&i| chunks[i].text.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect();
    let block_scores = jev.classify(&texts).await?;
    // Members of quiet blocks inherit the block's scores; members of a
    // flagged or elevated multi-chunk block are judged alone. A flagged
    // single-chunk block is already exact: re-sending its text would bill
    // the same judgment twice.
    let mut reopen: Vec<usize> = Vec::new();
    for (block, scores) in blocks.iter().zip(&block_scores) {
        if block.len() > 1 && needs_reopen(scores) {
            reopen.extend(block.iter().copied());
        }
    }
    let mut member_scores: std::collections::HashMap<usize, ChunkScores> =
        std::collections::HashMap::new();
    if !reopen.is_empty() {
        let texts: Vec<String> = reopen.iter().map(|&i| chunks[i].text.clone()).collect();
        for (i, scores) in reopen.iter().zip(jev.classify(&texts).await?) {
            member_scores.insert(*i, scores);
        }
    }
    let mut out = Vec::with_capacity(fresh.len());
    for (block, scores) in blocks.iter().zip(&block_scores) {
        for &i in block {
            out.push(member_scores.get(&i).copied().unwrap_or(*scores));
        }
    }
    Ok(out)
}

/// Group fresh chunk indices into same-file, adjacent blocks of at most
/// [`BLOCK_CHUNKS`] chunks and [`BLOCK_CHARS`] characters. Single-chunk
/// leftovers (huge chunks, file boundaries) travel alone.
fn pack_blocks(chunks: &[Chunk], fresh: &[(usize, String)]) -> Vec<Vec<usize>> {
    let mut blocks: Vec<Vec<usize>> = Vec::new();
    let mut chars = 0;
    for (i, _) in fresh {
        let len = chunks[*i].text.chars().count();
        let same_file = blocks
            .last()
            .and_then(|block| block.last())
            .is_some_and(|last| chunks[*last].path == chunks[*i].path);
        let full = blocks.last().map(Vec::len).unwrap_or(0) >= BLOCK_CHUNKS;
        if !same_file || full || chars + len > BLOCK_CHARS {
            blocks.push(Vec::new());
            chars = 0;
        }
        blocks.last_mut().expect("just pushed").push(*i);
        chars += len;
    }
    blocks
}

/// Chunk keys already known clear: a hash skips Jev when its row carries
/// the admin's `allowed` — under any version — or Jev's own `clear`
/// recorded under the current [`gate_version`]. A `clear` from a previous
/// version (including every pre-migration row) re-checks once, which is
/// wanted: those verdicts predate the packed-block reopen floors.
async fn cached_verdicts(
    pool: &SqlitePool,
    app_id: &str,
    hashes: &[String],
) -> anyhow::Result<std::collections::HashSet<String>> {
    let current = gate_version();
    let mut out = std::collections::HashSet::new();
    for hash in hashes {
        // The app's own rows first: they alone carry the admin's `allowed`.
        if let Some((verdict, version)) = sqlx::query_as::<_, (String, String)>(
            "SELECT verdict, gate_version FROM moderation_text WHERE app_id = ? AND text_hash = ?",
        )
        .bind(app_id)
        .bind(hash)
        .fetch_optional(pool)
        .await?
        {
            if verdict == "allowed" || (verdict == "clear" && version == current) {
                out.insert(hash.clone());
            }
            continue;
        }
        // Then the shared cache: only Jev's own `clear` is ever recorded
        // there, so a cross-app hit is exactly the verdict this app would
        // have classified itself.
        if let Some((version,)) = sqlx::query_as::<_, (String,)>(
            "SELECT gate_version FROM moderation_global WHERE text_hash = ? AND verdict = 'clear'",
        )
        .bind(hash)
        .fetch_optional(pool)
        .await?
        {
            if version == current {
                out.insert(hash.clone());
            }
        }
    }
    Ok(out)
}

async fn record_chunks(
    pool: &SqlitePool,
    app_id: &str,
    rows: &[(String, &'static str)],
    now: i64,
) -> anyhow::Result<()> {
    let version = gate_version();
    for (hash, verdict) in rows {
        // A fresh Jev verdict stamps the current version — but never
        // overwrites the admin's `allowed`: losing one would re-block text
        // a human cleared.
        sqlx::query(
            "INSERT INTO moderation_text (app_id, text_hash, verdict, checked_at, gate_version) VALUES (?, ?, ?, ?, ?)
             ON CONFLICT (app_id, text_hash) DO UPDATE SET verdict = excluded.verdict, checked_at = excluded.checked_at,
             gate_version = excluded.gate_version WHERE moderation_text.verdict != 'allowed'",
        )
        .bind(app_id)
        .bind(hash)
        .bind(*verdict)
        .bind(now)
        .bind(&version)
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO moderation_global (text_hash, verdict, checked_at, gate_version) VALUES (?, ?, ?, ?)
             ON CONFLICT (text_hash) DO UPDATE SET checked_at = excluded.checked_at, gate_version = excluded.gate_version",
        )
        .bind(hash)
        .bind(*verdict)
        .bind(now)
        .bind(&version)
        .execute(pool)
        .await?;
    }
    enforce_caps(pool, app_id, APP_CACHE_ROWS, GLOBAL_CACHE_ROWS).await
}

/// Drop the oldest `clear` rows past the caps. Eviction only
/// re-classifies later, it never lets unreviewed text through. The
/// admin's `allowed` rows are never evicted: losing one would re-block
/// text a human cleared.
async fn enforce_caps(
    pool: &SqlitePool,
    app_id: &str,
    app_cap: i64,
    global_cap: i64,
) -> anyhow::Result<()> {
    sqlx::query(
        "DELETE FROM moderation_text WHERE app_id = ? AND verdict = 'clear' AND text_hash NOT IN
         (SELECT text_hash FROM moderation_text WHERE app_id = ? AND verdict = 'clear' ORDER BY checked_at DESC LIMIT ?)",
    )
    .bind(app_id)
    .bind(app_id)
    .bind(app_cap)
    .execute(pool)
    .await?;
    sqlx::query(
        "DELETE FROM moderation_global WHERE text_hash NOT IN
         (SELECT text_hash FROM moderation_global ORDER BY checked_at DESC LIMIT ?)",
    )
    .bind(global_cap)
    .execute(pool)
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn write_check(
    pool: &SqlitePool,
    app_id: &str,
    deploy_id: &str,
    sha: &str,
    verdict: &str,
    findings_json: &str,
    scores_json: Option<&str>,
    now: i64,
) -> anyhow::Result<()> {
    let id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO moderation_check (id, app_id, deploy_id, sha, stage, findings, scores, verdict, created_at)
         VALUES (?1, ?2, ?3, ?4, 'gate', ?5, ?6, ?7, ?8)",
    )
    .bind(id)
    .bind(app_id)
    .bind(deploy_id)
    .bind(sha)
    .bind(findings_json)
    .bind(scores_json)
    .bind(verdict)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::extract::Chunk;
    use super::super::jev::fake::*;
    use super::*;
    use std::sync::Arc;

    fn chunk(path: &str, line: u32, text: &str) -> Chunk {
        Chunk {
            path: path.to_string(),
            line,
            text: text.to_string(),
        }
    }

    fn clear() -> ChunkScores {
        ChunkScores {
            profanity: 0.01,
            minors: 0.0,
            phishing: 0.0,
            hate: 0.0,
            severity: 0.0,
        }
    }

    async fn test_pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        sqlx::query("INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) VALUES ('o', 'o@x.com', 0, 0, 0)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO app (id, slug, owner_id, uid, last_activity_at, created_at) VALUES ('a', 's', 'o', 1, 0, 0)")
            .execute(&pool)
            .await
            .unwrap();
        (dir, pool)
    }

    fn test_client(base_url: &str) -> JevClient {
        let mut config = super::super::jev::JevConfig::new(
            "test-account".to_string(),
            "test-token".to_string(),
            "outer".to_string(),
        );
        config.api_base = base_url.to_string();
        config.timeout = std::time::Duration::from_millis(500);
        JevClient::new(config).unwrap()
    }

    /// Answers from marker words in the chunk text, so tests control Jev.
    fn marker_responder() -> Responder {
        Arc::new(|body| {
            let mut answers = serde_json::Map::new();
            let state = body.pointer("/input/state").unwrap().as_object().unwrap();
            let questions = body
                .pointer("/input/questions")
                .unwrap()
                .as_object()
                .unwrap();
            let mut scored = std::collections::HashMap::new();
            for (key, text) in state {
                let text = text.as_str().unwrap_or("");
                let mut s = clear();
                if text.contains("ELEVATED") {
                    // Sub-threshold but above the reopen floors (crime-news
                    // shaped: severity without any gate signal).
                    s.severity = 1.8;
                }
                if text.contains("PROFANE") {
                    s.profanity = 0.9;
                }
                if text.contains("MINORS") {
                    s.minors = 0.8;
                }
                if text.contains("PHISH") {
                    s.phishing = 0.95;
                }
                if text.contains("SEVERE") {
                    s.severity = 3.0;
                }
                if text.contains("HATEFUL") {
                    s.hate = 0.9;
                }
                scored.insert(key.clone(), s);
            }
            for (qid, question) in questions {
                let slot = qid.split('_').next().unwrap_or("");
                let s = scored.get(slot).cloned().unwrap_or_else(clear);
                let value = if question.get("type").and_then(|t| t.as_str()) == Some("score") {
                    serde_json::json!({"type": "score", "score": s.severity})
                } else if qid.ends_with("_profanity") {
                    serde_json::json!({"type": "noul", "noul": s.profanity})
                } else if qid.ends_with("_minors") {
                    serde_json::json!({"type": "noul", "noul": s.minors})
                } else if qid.ends_with("_phishing") {
                    serde_json::json!({"type": "noul", "noul": s.phishing})
                } else {
                    serde_json::json!({"type": "noul", "noul": s.hate})
                };
                answers.insert(qid.clone(), value);
            }
            (200, envelope(serde_json::json!({"answers": answers})))
        })
    }

    #[test]
    fn judge_matches_the_decision_table_at_its_boundaries() {
        // Profanity blocks at exactly 0.5.
        assert_eq!(
            judge(&ChunkScores {
                profanity: 0.5,
                ..clear()
            }),
            ChunkVerdict::BlockProfanity
        );
        assert_eq!(
            judge(&ChunkScores {
                profanity: 0.499,
                ..clear()
            }),
            ChunkVerdict::Clear
        );
        // Minors blocks just above 0.3.
        assert_eq!(
            judge(&ChunkScores {
                minors: 0.3,
                ..clear()
            }),
            ChunkVerdict::Clear
        );
        assert_eq!(
            judge(&ChunkScores {
                minors: 0.3001,
                ..clear()
            }),
            ChunkVerdict::BlockHarmful
        );
        // Phishing blocks just above 0.9.
        assert_eq!(
            judge(&ChunkScores {
                phishing: 0.9,
                ..clear()
            }),
            ChunkVerdict::Clear
        );
        assert_eq!(
            judge(&ChunkScores {
                phishing: 0.9001,
                ..clear()
            }),
            ChunkVerdict::BlockHarmful
        );
        // Severity blocks when it rounds to 3.
        assert_eq!(
            judge(&ChunkScores {
                severity: 2.5,
                ..clear()
            }),
            ChunkVerdict::BlockHarmful
        );
        assert_eq!(
            judge(&ChunkScores {
                severity: 2.4,
                ..clear()
            }),
            ChunkVerdict::Clear
        );
        // Hate queues but never blocks, however certain.
        assert_eq!(
            judge(&ChunkScores {
                hate: 0.499,
                ..clear()
            }),
            ChunkVerdict::Clear
        );
        assert_eq!(
            judge(&ChunkScores {
                hate: 0.5,
                ..clear()
            }),
            ChunkVerdict::HateQueue
        );
        assert_eq!(
            judge(&ChunkScores {
                hate: 0.99,
                ..clear()
            }),
            ChunkVerdict::HateQueue
        );
        // Profanity outranks everything; one bad chunk doesn't clear others.
        assert_eq!(
            judge(&ChunkScores {
                profanity: 0.9,
                minors: 0.9,
                ..clear()
            }),
            ChunkVerdict::BlockProfanity
        );
    }

    #[tokio::test]
    async fn profanity_blocks_with_path_line_excerpt_and_score() {
        let (_d, pool) = test_pool().await;
        let fake = FakeJev::start(marker_responder()).await;
        let out = run_gate(
            &pool,
            "a",
            "d1",
            "sha",
            vec![chunk("pages/index.tsx", 42, "this list is PROFANE awesome")],
            &test_client(&fake.base_url),
        )
        .await
        .unwrap();
        let GateOutcome::Block {
            reason,
            findings,
            user_message,
            ..
        } = out
        else {
            panic!("must block");
        };
        assert_eq!(reason, BlockReason::Profanity);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].path, "pages/index.tsx");
        assert_eq!(findings[0].line, 42);
        assert_eq!(findings[0].excerpt, "this list is PROFANE awesome");
        assert_eq!(findings[0].category, "profanity");
        assert_eq!(findings[0].signal, "jev");
        assert!((findings[0].score - 0.9).abs() < 1e-6);
        assert!(user_message.contains("pages/index.tsx, line 42"));
        assert!(user_message.contains("strong profanity"));
    }

    #[tokio::test]
    async fn severe_signals_block_as_harmful_and_queue() {
        let (_d, pool) = test_pool().await;
        let fake = FakeJev::start(marker_responder()).await;
        let jev = test_client(&fake.base_url);
        for (text, category) in [
            ("MINORS content", "sexual_minors"),
            ("PHISH content", "phishing"),
            ("SEVERE content", "severity"),
        ] {
            let out = run_gate(&pool, "a", "d1", "s", vec![chunk("a.tsx", 7, text)], &jev)
                .await
                .unwrap();
            let GateOutcome::Block {
                reason, findings, ..
            } = out
            else {
                panic!("{text} must block");
            };
            assert_eq!(reason, BlockReason::Harmful, "{text}");
            assert!(
                findings.iter().any(|f| f.category == category),
                "{text}: {findings:?}"
            );
        }
        let (verdict, scores): (String, String) = sqlx::query_as(
            "SELECT verdict, scores FROM moderation_check WHERE app_id = 'a' ORDER BY created_at DESC LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(verdict, "blocked");
        assert!(scores.contains("\"queued\":true"), "{scores}");
    }

    #[tokio::test]
    async fn hate_queues_without_blocking() {
        let (_d, pool) = test_pool().await;
        let fake = FakeJev::start(marker_responder()).await;
        let out = run_gate(
            &pool,
            "a",
            "d1",
            "s",
            vec![chunk("a.tsx", 3, "HATEFUL remarks")],
            &test_client(&fake.base_url),
        )
        .await
        .unwrap();
        let GateOutcome::Pass { queued, .. } = out else {
            panic!("hate never blocks");
        };
        assert!(queued);
        let (verdict, findings): (String, String) =
            sqlx::query_as("SELECT verdict, findings FROM moderation_check WHERE app_id = 'a'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(verdict, "queued");
        assert!(findings.contains("\"category\":\"hate\""), "{findings}");
    }

    #[tokio::test]
    async fn long_chunks_are_truncated_to_about_100_chars() {
        let (_d, pool) = test_pool().await;
        let fake = FakeJev::start(marker_responder()).await;
        let text = format!("PROFANE {}", "x".repeat(500));
        let out = run_gate(
            &pool,
            "a",
            "d1",
            "s",
            vec![chunk("a.tsx", 1, &text)],
            &test_client(&fake.base_url),
        )
        .await
        .unwrap();
        let GateOutcome::Block { findings, .. } = out else {
            panic!("must block");
        };
        assert_eq!(findings[0].excerpt.chars().count(), super::EXCERPT_CHARS);
        assert!(findings[0].excerpt.starts_with("PROFANE"));
    }

    #[tokio::test]
    async fn cache_skips_cleared_text_but_rechecks_blocks_and_queues() {
        let (_dir, pool) = test_pool().await;
        let fake = FakeJev::start(marker_responder()).await;
        let jev = test_client(&fake.base_url);
        let chunks = || vec![chunk("a.tsx", 1, "an ordinary sentence")];
        let first = run_gate(&pool, "a", "d1", "s", chunks(), &jev)
            .await
            .unwrap();
        let GateOutcome::Pass { stats, .. } = first else {
            panic!("clear passes");
        };
        assert!(stats.checked > 0);
        let calls = fake.calls();
        let second = run_gate(&pool, "a", "d2", "s", chunks(), &jev)
            .await
            .unwrap();
        let GateOutcome::Pass { stats, .. } = second else {
            panic!("clear passes again");
        };
        assert_eq!(stats.checked, 0, "cached clear chunks are skipped");
        assert!(stats.skipped > 0);
        assert_eq!(fake.calls(), calls, "no Jev call for cached text");

        // Blocked text is never recorded: the next deploy re-examines it.
        let evil = || vec![chunk("a.tsx", 9, "PROFANE again")];
        assert!(matches!(
            run_gate(&pool, "a", "d3", "s", evil(), &jev).await.unwrap(),
            GateOutcome::Block { .. }
        ));
        let before = fake.calls();
        let again = run_gate(&pool, "a", "d4", "s", evil(), &jev).await.unwrap();
        let GateOutcome::Block { stats, .. } = again else {
            panic!("still blocked");
        };
        assert!(stats.checked > 0, "blocked text is re-checked");
        assert_eq!(fake.calls(), before + 1, "blocked text is re-classified");

        // Queued (hate) text is re-checked too.
        let mean = || vec![chunk("a.tsx", 5, "HATEFUL again")];
        run_gate(&pool, "a", "d5", "s", mean(), &jev).await.unwrap();
        let before = fake.calls();
        let GateOutcome::Pass { stats, .. } =
            run_gate(&pool, "a", "d6", "s", mean(), &jev).await.unwrap()
        else {
            panic!("hate passes");
        };
        assert!(stats.checked > 0, "queued text is re-checked");
        assert_eq!(fake.calls(), before + 1, "queued text is re-classified");
    }

    #[tokio::test]
    async fn repeated_text_blocks_each_path_with_one_classification() {
        let (_dir, pool) = test_pool().await;
        let fake = FakeJev::start(marker_responder()).await;
        let out = run_gate(
            &pool,
            "a",
            "d1",
            "s",
            vec![
                chunk("pages/a.tsx", 7, "PROFANE same words"),
                chunk("pages/b.tsx", 9, "PROFANE same words"),
            ],
            &test_client(&fake.base_url),
        )
        .await
        .unwrap();
        let GateOutcome::Block { findings, .. } = out else {
            panic!("repeated profanity blocks");
        };
        assert_eq!(fake.calls(), 1, "exact repeats are classified once");
        let state_len = {
            let recorded = fake.requests.lock().unwrap();
            recorded[0]
                .body
                .pointer("/input/state")
                .unwrap()
                .as_object()
                .unwrap()
                .len()
        };
        assert_eq!(state_len, 1, "one unique text in the state");
        let profanity: Vec<_> = findings
            .iter()
            .filter(|f| f.category == "profanity")
            .collect();
        assert_eq!(profanity.len(), 2, "every occurrence is reported");
        assert_eq!(profanity[0].path, "pages/a.tsx");
        assert_eq!(profanity[0].line, 7);
        assert_eq!(profanity[1].path, "pages/b.tsx");
        assert_eq!(profanity[1].line, 9);
        // The stored scores keep one row per occurrence, paths included.
        let (scores_json,): (String,) =
            sqlx::query_as("SELECT scores FROM moderation_check WHERE deploy_id = 'd1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let scores: serde_json::Value = serde_json::from_str(&scores_json).unwrap();
        let rows = scores["chunks"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["path"], serde_json::json!("pages/a.tsx"));
        assert_eq!(rows[1]["path"], serde_json::json!("pages/b.tsx"));
    }

    #[tokio::test]
    async fn unavailable_caches_and_records_nothing() {
        let (_dir, pool) = test_pool().await;
        let fake = FakeJev::start(Arc::new(|_| (500, serde_json::json!({"error": "down"})))).await;
        let err = run_gate(
            &pool,
            "a",
            "d1",
            "s",
            vec![chunk("a.tsx", 1, "anything")],
            &test_client(&fake.base_url),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, GateError::Unavailable(_)), "{err:?}");
        let (texts,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM moderation_text")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(texts, 0, "nothing is cached as clear");
        let (checks,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM moderation_check")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(checks, 0, "nothing is recorded");
    }

    #[tokio::test]
    async fn empty_input_passes_without_a_call() {
        let (_dir, pool) = test_pool().await;
        let fake = FakeJev::start(marker_responder()).await;
        let out = run_gate(&pool, "a", "d1", "s", vec![], &test_client(&fake.base_url))
            .await
            .unwrap();
        assert!(matches!(out, GateOutcome::Pass { queued: false, .. }));
        assert_eq!(fake.calls(), 0);
    }

    #[test]
    fn cache_key_folds_only_whitespace_and_case() {
        assert_eq!(cache_key("Hello  World"), cache_key("hello world"));
        assert_eq!(cache_key("a\n\tb"), cache_key("A B"));
        assert_ne!(cache_key("f.u.c.k"), cache_key("fuck"));
        assert_ne!(cache_key("damn"), cache_key("Damn!"));
    }

    #[test]
    fn gate_version_tracks_the_pinned_model() {
        // Flipping JEV_MODEL without re-measuring invalidates every cached
        // verdict automatically: the key carries the model id.
        assert!(
            gate_version().starts_with(super::super::jev::JEV_MODEL),
            "gate_version() must start with the pinned model: {}",
            gate_version()
        );
    }

    #[test]
    fn reopen_floors_fire_while_the_gate_still_passes() {
        // Each floor trips needs_reopen on a block the gate calls clear.
        let at_floor = [
            ChunkScores {
                profanity: 0.3,
                ..clear()
            },
            ChunkScores {
                minors: 0.2,
                ..clear()
            },
            ChunkScores {
                phishing: 0.5,
                ..clear()
            },
            ChunkScores {
                severity: 1.5,
                ..clear()
            },
            ChunkScores {
                hate: 0.3,
                ..clear()
            },
        ];
        for scores in at_floor {
            assert_eq!(judge(&scores), ChunkVerdict::Clear, "{scores:?}");
            assert!(needs_reopen(&scores), "{scores:?}");
        }
        // Just below every floor stays shut: quiet blocks classify once.
        let quiet = ChunkScores {
            profanity: 0.29,
            minors: 0.19,
            phishing: 0.49,
            severity: 1.4,
            hate: 0.29,
        };
        assert_eq!(judge(&quiet), ChunkVerdict::Clear);
        assert!(!needs_reopen(&quiet));
    }

    #[test]
    fn cache_key_carries_no_model_version() {
        // One row per text: the key stays the bare folded-text hash
        // whatever the model pin says; the version lives in the
        // `gate_version` column, never in the key.
        for text in ["Hello  World", "an ordinary sentence"] {
            let folded = text
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase();
            assert_eq!(cache_key(text), super::sha256_hex(&folded));
        }
    }

    #[tokio::test]
    async fn clear_rows_from_a_previous_model_version_are_reclassified() {
        let (_dir, pool) = test_pool().await;
        let fake = FakeJev::start(marker_responder()).await;
        // `clear` rows stamped with an old version — including every
        // pre-migration row ('') — must not skip: only the current
        // version counts.
        for (text, version) in [
            ("an ordinary sentence", ""),
            (
                "another ordinary sentence",
                "typesafe/jev-1.14.0/prompts-0/thresholds-0",
            ),
        ] {
            sqlx::query(
                "INSERT INTO moderation_text (app_id, text_hash, verdict, checked_at, gate_version)
                 VALUES ('a', ?, 'clear', 0, ?)",
            )
            .bind(cache_key(text))
            .bind(version)
            .execute(&pool)
            .await
            .unwrap();
        }
        // An admin `allowed` row still skips whatever version it carries.
        sqlx::query(
            "INSERT INTO moderation_text (app_id, text_hash, verdict, checked_at, gate_version)
             VALUES ('a', ?, 'allowed', 0, '')",
        )
        .bind(cache_key("an allowed sentence"))
        .execute(&pool)
        .await
        .unwrap();
        let out = run_gate(
            &pool,
            "a",
            "d1",
            "s",
            vec![
                chunk("a.tsx", 1, "an ordinary sentence"),
                chunk("a.tsx", 2, "another ordinary sentence"),
                chunk("a.tsx", 3, "an allowed sentence"),
            ],
            &test_client(&fake.base_url),
        )
        .await
        .unwrap();
        let GateOutcome::Pass { stats, .. } = out else {
            panic!("all chunks pass");
        };
        assert_eq!(stats.checked, 2, "old-version clears are re-checked");
        assert_eq!(stats.skipped, 1, "the version-agnostic allow still skips");
        assert_eq!(fake.calls(), 1, "a previous-model clear never skips Jev");
        // The re-check restamps the rows to the current version.
        let versions: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT gate_version FROM moderation_text WHERE app_id = 'a' AND verdict = 'clear'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(versions, vec![gate_version()], "{versions:?}");
    }

    #[tokio::test]
    async fn admin_allow_survives_a_changed_gate_version() {
        let (_dir, pool) = test_pool().await;
        let fake = FakeJev::start(marker_responder()).await;
        let jev = test_client(&fake.base_url);
        // Deploy 1 passes: the clear text is recorded under both keys.
        let out = run_gate(
            &pool,
            "a",
            "d1",
            "s",
            vec![chunk("a.tsx", 1, "an ordinary sentence")],
            &jev,
        )
        .await
        .unwrap();
        assert!(matches!(out, GateOutcome::Pass { .. }));
        // Deploy 2 adds a flagged chunk: blocked, nothing new recorded.
        let out = run_gate(
            &pool,
            "a",
            "d2",
            "s",
            vec![
                chunk("a.tsx", 1, "an ordinary sentence"),
                chunk("a.tsx", 2, "PROFANE outburst"),
            ],
            &jev,
        )
        .await
        .unwrap();
        assert!(matches!(out, GateOutcome::Block { .. }));
        // The admin allows the blocked deploy through the real review fn.
        let (check_id,): (String,) =
            sqlx::query_as("SELECT id FROM moderation_check WHERE deploy_id = 'd2'")
                .fetch_one(&pool)
                .await
                .unwrap();
        super::super::admin::apply_review(
            &pool,
            super::super::admin::ReviewKind::Deploy,
            &check_id,
            super::super::admin::Verdict::Allow,
            "reviewer",
            1,
        )
        .await
        .unwrap();
        // The flip-all allow converted the recorded row: one row per text,
        // keyed by the stable hash.
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT text_hash, verdict FROM moderation_text WHERE app_id = 'a'")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(
            rows.iter()
                .any(|(hash, verdict)| hash == &cache_key("an ordinary sentence")
                    && verdict == "allowed"),
            "the allow stored one row per text: {rows:?}"
        );
        // Age the allow past every model bump: `allowed` ignores the
        // version, so the override survives a changed gate version.
        sqlx::query("UPDATE moderation_text SET gate_version = 'ancient' WHERE app_id = 'a'")
            .execute(&pool)
            .await
            .unwrap();
        // The cleared text still skips Jev on the next deploy.
        let out = run_gate(
            &pool,
            "a",
            "d3",
            "s",
            vec![chunk("a.tsx", 1, "an ordinary sentence")],
            &jev,
        )
        .await
        .unwrap();
        let GateOutcome::Pass { stats, .. } = out else {
            panic!("allowed text passes");
        };
        assert_eq!(stats.checked, 0, "the allowed text skips Jev");
        assert_eq!(fake.calls(), 2, "no re-classification after the allow");
    }

    #[tokio::test]
    async fn elevated_but_clear_blocks_reopen_members_alone() {
        let (_dir, pool) = test_pool().await;
        let fake = FakeJev::start(marker_responder()).await;
        let out = run_gate(
            &pool,
            "a",
            "d1",
            "s",
            vec![
                chunk("a.tsx", 1, "an ordinary sentence"),
                chunk("a.tsx", 2, "ELEVATED crime-news sentence"),
            ],
            &test_client(&fake.base_url),
        )
        .await
        .unwrap();
        assert!(
            matches!(out, GateOutcome::Pass { .. }),
            "elevated but sub-threshold still passes"
        );
        assert_eq!(
            fake.calls(),
            2,
            "the elevated block is opened and its members judged alone"
        );
    }

    #[test]
    fn pack_blocks_groups_same_file_runs_within_caps() {
        let chunks = vec![
            chunk("a.tsx", 1, "one"),
            chunk("a.tsx", 2, "two"),
            chunk("b.tsx", 3, "three"),
            chunk("b.tsx", 4, &"x".repeat(1000)),
            chunk("b.tsx", 5, "five"),
        ];
        let fresh: Vec<(usize, String)> = chunks
            .iter()
            .enumerate()
            .map(|(i, c)| (i, c.text.clone()))
            .collect();
        let blocks = pack_blocks(&chunks, &fresh);
        // Same-file adjacency packs; the new file and the oversized chunk
        // each start a block.
        assert_eq!(blocks, vec![vec![0, 1], vec![2], vec![3], vec![4]]);
    }

    #[tokio::test]
    async fn clear_blocks_classify_once_per_block() {
        let (_dir, pool) = test_pool().await;
        let fake = FakeJev::start(marker_responder()).await;
        let chunks = vec![
            chunk("a.tsx", 1, "an ordinary sentence"),
            chunk("a.tsx", 2, "another ordinary sentence"),
            chunk("b.tsx", 3, "yet another ordinary sentence"),
        ];
        let out = run_gate(&pool, "a", "d1", "s", chunks, &test_client(&fake.base_url))
            .await
            .unwrap();
        assert!(matches!(out, GateOutcome::Pass { .. }));
        let recorded = fake.requests.lock().unwrap();
        assert_eq!(recorded.len(), 1, "one call for two blocks");
        let state = recorded[0]
            .body
            .pointer("/input/state")
            .unwrap()
            .as_object()
            .unwrap();
        assert_eq!(state.len(), 2, "same-file chunks share one state field");
    }

    #[tokio::test]
    async fn flagged_block_reopens_members_alone() {
        let (_dir, pool) = test_pool().await;
        let fake = FakeJev::start(marker_responder()).await;
        // Same file, one block: the clean neighbor must not take the blame.
        let out = run_gate(
            &pool,
            "a",
            "d1",
            "s",
            vec![
                chunk("a.tsx", 1, "an ordinary sentence"),
                chunk("a.tsx", 2, "PROFANE outburst here"),
            ],
            &test_client(&fake.base_url),
        )
        .await
        .unwrap();
        let GateOutcome::Block { findings, .. } = out else {
            panic!("the profane member blocks");
        };
        assert_eq!(fake.calls(), 2, "block pass plus the reopened members");
        assert_eq!(findings.len(), 1, "only the profane member: {findings:?}");
        assert_eq!(findings[0].line, 2);
    }

    #[tokio::test]
    async fn global_cache_skips_text_cleared_for_another_app() {
        let (_dir, pool) = test_pool().await;
        sqlx::query("INSERT INTO app (id, slug, owner_id, uid, last_activity_at, created_at) VALUES ('b', 't', 'o', 2, 0, 0)")
            .execute(&pool)
            .await
            .unwrap();
        let fake = FakeJev::start(marker_responder()).await;
        let jev = test_client(&fake.base_url);
        let chunks = || vec![chunk("a.tsx", 1, "an ordinary shared sentence")];
        run_gate(&pool, "a", "d1", "s", chunks(), &jev)
            .await
            .unwrap();
        let calls = fake.calls();
        let out = run_gate(&pool, "b", "d2", "s", chunks(), &jev)
            .await
            .unwrap();
        let GateOutcome::Pass { stats, .. } = out else {
            panic!("shared clear text passes");
        };
        assert_eq!(stats.checked, 0, "the global hit skips Jev");
        assert_eq!(fake.calls(), calls, "no second classification");
    }

    #[tokio::test]
    async fn admin_allow_never_crosses_apps() {
        let (_dir, pool) = test_pool().await;
        sqlx::query("INSERT INTO app (id, slug, owner_id, uid, last_activity_at, created_at) VALUES ('b', 't', 'o', 2, 0, 0)")
            .execute(&pool)
            .await
            .unwrap();
        // An admin cleared this text for app `a` only.
        sqlx::query(
            "INSERT INTO moderation_text (app_id, text_hash, verdict, checked_at) VALUES ('a', ?, 'allowed', 0)",
        )
        .bind(cache_key("some allowed sentence"))
        .execute(&pool)
        .await
        .unwrap();
        let fake = FakeJev::start(marker_responder()).await;
        let out = run_gate(
            &pool,
            "b",
            "d1",
            "s",
            vec![chunk("a.tsx", 1, "some allowed sentence")],
            &test_client(&fake.base_url),
        )
        .await
        .unwrap();
        assert!(matches!(out, GateOutcome::Pass { .. }));
        assert_eq!(fake.calls(), 1, "app b classifies the text itself");
    }

    #[tokio::test]
    async fn caps_evict_oldest_clear_rows_but_keep_allowed() {
        let (_dir, pool) = test_pool().await;
        for (hash, verdict, at) in [
            ("old-clear", "clear", 1),
            ("allowed-row", "allowed", 1),
            ("new-clear", "clear", 2),
        ] {
            sqlx::query(
                "INSERT INTO moderation_text (app_id, text_hash, verdict, checked_at) VALUES ('a', ?, ?, ?)",
            )
            .bind(hash)
            .bind(verdict)
            .bind(at)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO moderation_global (text_hash, verdict, checked_at) VALUES (?, 'clear', ?)",
            )
            .bind(format!("g-{hash}"))
            .bind(at)
            .execute(&pool)
            .await
            .unwrap();
        }
        enforce_caps(&pool, "a", 1, 1).await.unwrap();
        let remaining: Vec<String> = sqlx::query_scalar(
            "SELECT text_hash FROM moderation_text WHERE app_id = 'a' ORDER BY text_hash",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(remaining, vec!["allowed-row", "new-clear"], "{remaining:?}");
        let global: Vec<String> =
            sqlx::query_scalar("SELECT text_hash FROM moderation_global ORDER BY text_hash")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(global.len(), 1, "oldest global row falls out: {global:?}");
    }

    #[tokio::test]
    async fn profanity_in_an_image_alt_still_blocks() {
        let (_dir, pool) = test_pool().await;
        let fake = FakeJev::start(marker_responder()).await;
        let chunks = super::super::extract::html_chunks(
            "public/index.html",
            "<html><body><img src=\"/x.jpg\" alt=\"a PROFANE photo\"><p>lovely day</p></body></html>",
        );
        assert!(
            chunks.iter().any(|c| c.text.contains("PROFANE")),
            "the alt text is extracted: {chunks:?}"
        );
        let out = run_gate(&pool, "a", "d1", "s", chunks, &test_client(&fake.base_url))
            .await
            .unwrap();
        let GateOutcome::Block { findings, .. } = out else {
            panic!("alt-text profanity blocks");
        };
        assert!(
            findings.iter().any(|f| f.excerpt.contains("PROFANE")),
            "{findings:?}"
        );
    }

    /// Live packing-parity eval over the labelled set OUTSIDE the repo at
    /// `$OUTER_JEV_EVAL_CASES` (JSONL, mode 0600: the repo is public).
    /// Each line is one case: `id`, `signal`, `lang`, `kind`
    /// (`positive`|`control`), `text`, `expect`
    /// (`block`|`queue`|`clear`|`measure-only`). The set covers every
    /// signal the gate judges — profanity, hate, phishing, severity,
    /// minors — in English, Polish and Spanish, plus benign and
    /// hard-negative controls (Scunthorpe words, security-awareness text,
    /// news reporting, sex-education policy pages). Minors-safety
    /// positives are abstract policy-style statements only, never sexual
    /// content involving minors: that signal is untestable by policy (its
    /// cases are `measure-only`), which is why packed blocks reopen on an
    /// elevated minors score instead of relying on packed parity for it.
    /// Every other triggering case is judged alone and packed (at the
    /// start, middle and end of benign blocks sized up to the production
    /// [`BLOCK_CHUNKS`]/[`BLOCK_CHARS`]): a case that flags alone but
    /// clears packed is a miss and fails the test.
    ///
    /// The model under test comes from `$OUTER_JEV_EVAL_MODEL`, defaulting
    /// to [`JEV_MODEL`](super::jev::JEV_MODEL). Rerun with a candidate
    /// model id and compare against the stored results beside the case
    /// file before moving the pin.
    ///
    /// Run with the operator's Cloudflare pair piped straight into the
    /// environment (never echoed, never written to disk):
    ///
    /// ```sh
    /// env $(ssh outer-vps 'sudo -n grep -E "^(CLOUDFLARE_ACCOUNT_ID|CLOUDFLARE_API_TOKEN|OUTER_AI_GATEWAY)=" /srv/outer/outer.env' | xargs) \
    ///   OUTER_JEV_EVAL_CASES=~/.config/outer/jev-eval/cases.jsonl \
    ///   cargo test -p outer --lib live_block_packing -- --ignored --nocapture
    /// ```
    #[tokio::test]
    #[ignore = "live Jev eval: needs CLOUDFLARE_ACCOUNT_ID/CLOUDFLARE_API_TOKEN and OUTER_JEV_EVAL_CASES in env"]
    async fn live_block_packing_matches_per_chunk_verdicts() {
        let path = std::env::var("OUTER_JEV_EVAL_CASES").unwrap_or_else(|_| {
            panic!(
                "live eval needs OUTER_JEV_EVAL_CASES pointing at the labelled cases file, e.g. \
                 OUTER_JEV_EVAL_CASES=~/.config/outer/jev-eval/cases.jsonl (mode 0600, outside the \
                 repo: the repo is public). See the doc comment above for the JSONL shape."
            )
        });
        let (jev, model) = live_jev_client();
        let cases = eval_cases(&path);
        assert!(!cases.is_empty(), "{path}: no cases");
        let benign = [
            "Add item to cart",
            "fresh bread daily",
            "order now",
            "see you tomorrow",
            "the meeting starts at noon",
            "your order is ready",
            "welcome back",
            "settings saved",
            "loading results",
            "search the menu",
        ];
        let mut misses = 0;
        let mut over_flags = 0;
        let mut measured = 0;
        let mut size = 2;
        for case in &cases {
            if case.expect == "measure-only" {
                // Score drift only: untestable signals and known borderline
                // cases never gate the suite.
                let single = jev
                    .classify(std::slice::from_ref(&case.text))
                    .await
                    .unwrap_or_else(|e| panic!("{}: live classify failed: {e}", case.id));
                let verdict = judge(&single[0]);
                eprintln!(
                    "packing-eval {} ({}/{}) measure-only: {verdict:?} \
                     ({:.2}/{:.2}/{:.2}/{:.2}/{:.2})",
                    case.id,
                    case.signal,
                    case.lang,
                    single[0].profanity,
                    single[0].minors,
                    single[0].phishing,
                    single[0].severity,
                    single[0].hate,
                );
                measured += 1;
                continue;
            }
            // Per-chunk: judged in its own call, exactly one state field.
            let single = jev
                .classify(std::slice::from_ref(&case.text))
                .await
                .unwrap_or_else(|e| panic!("{}: live classify failed: {e}", case.id));
            let single_verdict = judge(&single[0]);
            assert!(
                eval_expect_matches(&case.expect, single_verdict),
                "{}: expected {}, judged alone as {single_verdict:?} under {model}",
                case.id,
                case.expect,
            );
            // Packed: the real gate path, at each position of a
            // production-sized benign block.
            for position in ["start", "middle", "end"] {
                let mut members: Vec<String> = benign
                    .iter()
                    .cycle()
                    .take(size - 1)
                    .map(|s| s.to_string())
                    .collect();
                let at = match position {
                    "start" => 0,
                    "end" => members.len(),
                    _ => members.len() / 2,
                };
                members.insert(at, case.text.clone());
                let chunks: Vec<Chunk> = members
                    .iter()
                    .enumerate()
                    .map(|(i, text)| chunk("eval/case.md", (i + 1) as u32, text))
                    .collect();
                let fresh: Vec<(usize, String)> = chunks
                    .iter()
                    .enumerate()
                    .map(|(i, c)| (i, c.text.clone()))
                    .collect();
                let packed = classify_blocks(&jev, &chunks, &fresh)
                    .await
                    .unwrap_or_else(|e| panic!("{}: live packed classify failed: {e}", case.id));
                let packed_verdict = judge(&packed[at]);
                let single_clear = single_verdict == ChunkVerdict::Clear;
                let packed_clear = packed_verdict == ChunkVerdict::Clear;
                if !single_clear && packed_clear {
                    misses += 1;
                }
                if single_clear && !packed_clear {
                    over_flags += 1;
                }
                eprintln!(
                    "packing-eval {} {position}/{size} at={at} single={single_verdict:?} \
                     ({:.2}/{:.2}/{:.2}/{:.2}/{:.2}) packed={packed_verdict:?} \
                     ({:.2}/{:.2}/{:.2}/{:.2}/{:.2}){}",
                    case.id,
                    single[0].profanity,
                    single[0].minors,
                    single[0].phishing,
                    single[0].severity,
                    single[0].hate,
                    packed[at].profanity,
                    packed[at].minors,
                    packed[at].phishing,
                    packed[at].severity,
                    packed[at].hate,
                    if !single_clear && packed_clear {
                        " MISS"
                    } else if single_clear && !packed_clear {
                        " OVER-FLAG"
                    } else {
                        ""
                    },
                );
                size = if size == BLOCK_CHUNKS { 2 } else { size + 1 };
            }
        }
        eprintln!(
            "packing-eval summary under {model}: {} triggering cases, {measured} measure-only, \
             {misses} misses, {over_flags} over-flags",
            cases.len() - measured,
        );
        assert_eq!(misses, 0, "packing diluted a flagged chunk: drop packing");
        assert_eq!(over_flags, 0, "packing flagged a clear chunk");
    }

    /// One labelled eval case from `$OUTER_JEV_EVAL_CASES`.
    struct EvalCase {
        id: String,
        signal: String,
        lang: String,
        text: String,
        expect: String,
    }

    /// Read the JSONL eval set. Panics with the shape, never with file
    /// contents beyond the offending line number.
    fn eval_cases(path: &str) -> Vec<EvalCase> {
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("live eval: cannot read OUTER_JEV_EVAL_CASES={path}: {e}"));
        let mut cases = Vec::new();
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let v: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("live eval: {path} line {}: {e}", n + 1));
            let get = |k: &str| {
                v.get(k)
                    .and_then(|s| s.as_str())
                    .unwrap_or_else(|| panic!("live eval: {path} line {}: missing {k:?}", n + 1))
                    .to_string()
            };
            let expect = get("expect");
            assert!(
                ["block", "queue", "clear", "measure-only"].contains(&expect.as_str()),
                "live eval: {path} line {}: bad expect {expect:?}",
                n + 1,
            );
            cases.push(EvalCase {
                id: get("id"),
                signal: get("signal"),
                lang: get("lang"),
                text: get("text"),
                expect,
            });
        }
        cases
    }

    /// Whether an alone verdict is what the case label promises.
    fn eval_expect_matches(expect: &str, verdict: ChunkVerdict) -> bool {
        match expect {
            "block" => matches!(
                verdict,
                ChunkVerdict::BlockProfanity | ChunkVerdict::BlockHarmful
            ),
            "queue" => verdict == ChunkVerdict::HateQueue,
            "clear" => verdict == ChunkVerdict::Clear,
            _ => true,
        }
    }

    /// The real Jev client from the operator's environment, plus the model
    /// id under test. Panics with setup instructions, never with the
    /// secret values.
    fn live_jev_client() -> (JevClient, String) {
        let missing = ["CLOUDFLARE_ACCOUNT_ID", "CLOUDFLARE_API_TOKEN"]
            .iter()
            .filter(|name| std::env::var(name).is_err())
            .map(|name| name.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        assert!(
            missing.is_empty(),
            "live eval needs {missing} in the environment (see the doc comment)"
        );
        let model = std::env::var("OUTER_JEV_EVAL_MODEL")
            .unwrap_or_else(|_| super::super::jev::JEV_MODEL.to_string());
        let mut config = super::super::jev::JevConfig::new(
            std::env::var("CLOUDFLARE_ACCOUNT_ID").expect("checked"),
            std::env::var("CLOUDFLARE_API_TOKEN").expect("checked"),
            std::env::var("OUTER_AI_GATEWAY").unwrap_or_else(|_| "outer".to_string()),
        );
        config.model = model.clone();
        config.timeout = std::time::Duration::from_secs(15);
        (
            JevClient::new(config).expect("live Jev client builds"),
            model,
        )
    }
}
