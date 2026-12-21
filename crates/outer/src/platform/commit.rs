//! The commit change-set vocabulary the platform trait carries: what one
//! commit writes, edits, moves and deletes, and every way it can be
//! refused. Noite applies the ops server-side; the error texts stay
//! byte-identical so agents read the same refusals with no local engine.

use serde::Deserialize;

/// Most files one commit may write or edit, so a folder of uploads fits.
/// Line-anchored edits and inserts count here too; a `patch` touches at most
/// this many files.
pub const MAX_WRITES_EDITS: usize = 100;
/// Largest `patch` input, in bytes.
pub const MAX_PATCH_BYTES: usize = 1024 * 1024;
/// Largest utf8 (text) file.
pub const MAX_TEXT_BYTES: usize = 256 * 1024;
/// Largest base64 (uploaded) file, decoded.
pub const MAX_UPLOAD_BYTES: usize = 10 * 1024 * 1024;
/// Largest decoded total across one commit's writes and edits (line edits,
/// inserts and patch results count the same as edits).
pub const MAX_COMMIT_BYTES: usize = 25 * 1024 * 1024;
/// Most moves one commit may carry.
pub const MAX_MOVES: usize = 1000;
/// Most deletes one commit may carry.
pub const MAX_DELETES: usize = 1000;
/// Commit message length, in chars.
pub const MAX_MESSAGE_CHARS: usize = 500;
/// Path length ceiling, in chars.
pub const MAX_PATH_CHARS: usize = 512;
/// Who the commit is attributed to. Set through `GIT_AUTHOR_*`/`GIT_COMMITTER_*`.
#[derive(Debug, Clone)]
pub struct Author {
    pub name: String,
    pub email: String,
}
/// The platform's own identity for commits no caller authored: lockfile
/// refreshes after a dependency change. Distinct from every caller
/// noreply identity, so history shows what the platform did on its own.
/// `domain` is the platform domain (`OUTER_DOMAIN`), the same value
/// caller identities build on.
pub fn platform_author(domain: &str) -> Author {
    Author {
        name: "Outer platform".to_string(),
        email: format!("platform@users.noreply.{domain}"),
    }
}

/// How a commit file's content is carried: `Text` is UTF-8, `Base64` raw bytes.
#[derive(Debug, Clone)]
pub enum WriteBody {
    Text(String),
    Base64(String),
}

/// One committed file: validated path plus content.
#[derive(Debug, Clone)]
pub struct FileWrite {
    pub path: String,
    pub body: WriteBody,
    /// Per-file CAS: the blob id `read_files` reported for this path. A
    /// mismatch fails with [`CommitError::BlobConflict`], so an unrelated
    /// concurrent edit never conflicts. `None` keeps last-writer-wins.
    pub expect_blob: Option<String>,
}

/// An exact-match replacement in the file at the base commit.
#[derive(Debug, Clone)]
pub struct Edit {
    pub path: String,
    pub old: String,
    pub new: String,
    pub replace_all: bool,
    /// Per-file CAS: the blob id `read_files` reported. See [`FileWrite`].
    pub expect_blob: Option<String>,
}

/// A line-range replacement in the file at the base commit. Lines are 1-based
/// and match `read_files` numbering; the range is inclusive, and an empty
/// `new` deletes the lines.
#[derive(Debug, Clone)]
pub struct LineEdit {
    pub path: String,
    pub start_line: u64,
    pub end_line: u64,
    pub new: String,
    /// Per-file CAS: the blob id `read_files` reported. See [`FileWrite`].
    pub expect_blob: Option<String>,
}

/// An insertion after a line in the file at the base commit. `after_line` 0
/// is the top of the file; `after_line` N (the file's line count) appends.
#[derive(Debug, Clone)]
pub struct Insert {
    pub path: String,
    pub after_line: u64,
    pub text: String,
    /// Per-file CAS: the blob id `read_files` reported. See [`FileWrite`].
    pub expect_blob: Option<String>,
}

/// A blob re-pointed within the tree, without reading its content.
#[derive(Debug, Clone)]
pub struct Move {
    pub from: String,
    pub to: String,
}

/// Everything one server-side commit changes, without the message, head CAS
/// and author. `commit`, `commit_preview` and `stage` share this shape plus
/// [`validate_changes`] and [`apply_changes`], so every path applies the
/// same order with the same errors.
#[derive(Debug, Clone, Default)]
pub struct CommitChanges {
    pub writes: Vec<FileWrite>,
    pub edits: Vec<Edit>,
    pub line_edits: Vec<LineEdit>,
    pub inserts: Vec<Insert>,
    /// One unified diff (or Codex `*** Begin Patch` block). A commit carrying
    /// a patch carries nothing else: mixing is refused with
    /// [`CommitError::MixedPatch`].
    pub patch: Option<String>,
    pub deletes: Vec<String>,
    pub moves: Vec<Move>,
}

/// Everything one server-side commit carries.
#[derive(Debug, Clone)]
pub struct CommitRequest {
    pub message: String,
    pub base: Option<String>,
    pub changes: CommitChanges,
    pub author: Author,
}

/// Every way a commit can fail. Each input cap has its own variant with a
/// message an agent can act on; only genuinely unexpected failures are
/// `Internal`.
#[derive(Debug, thiserror::Error)]
pub enum CommitError {
    #[error("commit needs at least one write, edit, line edit, insert, patch, move or delete")]
    EmptyChange,
    #[error(
        "commit exceeds {MAX_WRITES_EDITS} combined writes, edits, line edits and inserts (got {count})"
    )]
    TooManyFiles { count: usize },
    #[error("commit exceeds {MAX_MOVES} moves (got {count})")]
    TooManyMoves { count: usize },
    #[error("commit exceeds {MAX_DELETES} deletes (got {count})")]
    TooManyDeletes { count: usize },
    #[error("commit exceeds {MAX_COMMIT_BYTES} bytes of files (got {bytes})")]
    TotalTooLarge { bytes: usize },
    #[error("{path} exceeds {MAX_TEXT_BYTES} bytes")]
    TextTooLarge { path: String },
    #[error("{path} looks binary (NUL byte in text)")]
    HasNul { path: String },
    #[error("bad base64 in {path}: {source}")]
    BadBase64 {
        path: String,
        #[source]
        source: base64::DecodeError,
    },
    #[error("{path} exceeds {MAX_UPLOAD_BYTES} decoded bytes")]
    FileTooLarge { path: String },
    #[error("commit message must be 1-{MAX_MESSAGE_CHARS} chars")]
    BadMessage,
    #[error("bad author: {0}")]
    BadAuthor(String),
    #[error(
        "{path} is both written and deleted in one commit — a draft ships as one commit, so the rule spans every stage call: keep the write or the delete, not both; ship/discard the draft and start over"
    )]
    BothWrittenAndDeleted { path: String },
    #[error("bad path {path:?}: {reason}")]
    BadPath { path: String, reason: &'static str },
    #[error(
        "{path} is written more than once in one commit — a draft ships as one commit, so the rule spans every stage call: put the final content in one write, or ship/discard the draft and start over"
    )]
    DuplicateWrite { path: String },
    #[error(
        "{path} is both written and edited in one commit — a draft ships as one commit, so the rule spans every stage call: keep the write or the edit, not both; put the final content in one write, or ship/discard the draft and start over"
    )]
    BothWrittenAndEdited { path: String },
    #[error(
        "blob conflict in {path}: expected blob {expected}, current {current}; re-read the file and retry with the fresh blob"
    )]
    BlobConflict {
        path: String,
        expected: String,
        current: String,
    },
    #[error(
        "line range {start_line}-{end_line} in {path} is out of range (the file has {total} lines)"
    )]
    OutOfRange {
        path: String,
        start_line: u64,
        end_line: u64,
        total: u64,
    },
    #[error(
        "insert after line {after_line} in {path} is out of range (the file has {total} lines)"
    )]
    InsertOutOfRange {
        path: String,
        after_line: u64,
        total: u64,
    },
    #[error(
        "overlapping line edits in {path}: ranges must not overlap, and inserts must not land inside a replaced range"
    )]
    OverlappingLines { path: String },
    #[error(
        "{path} mixes exact edits with line edits or inserts in one commit; send them as separate commits"
    )]
    MixedLineOps { path: String },
    #[error(
        "a commit carrying patch cannot also carry writes, edits, line edits, inserts, deletes or moves"
    )]
    MixedPatch,
    #[error("patch is too large ({bytes} bytes, over {MAX_PATCH_BYTES})")]
    PatchTooLarge { bytes: usize },
    #[error("bad patch: {0}")]
    BadPatch(String),
    #[error("patch hunk {hunk} in {file} does not apply: {reason}")]
    PatchReject {
        file: String,
        hunk: usize,
        reason: String,
    },
    #[error("invalid move: {0}")]
    BadMove(String),
    #[error("invalid edit in {path}: {reason}")]
    InvalidEdit { path: String, reason: &'static str },
    /// Exact-match edits whose `old` did not occur exactly once. Every
    /// failure is reported together (index into the request's edits, match
    /// count, and the closest file region for zero matches) so the agent
    /// fixes them in one retry.
    #[error("exact edits do not match:{0}")]
    EditMismatches(EditMismatches),
    #[error("{path} not found")]
    NotFound { path: String },
    #[error("unknown base {base:?}; main is {current}")]
    UnknownBase { base: String, current: String },
    #[error("unknown preview base {base:?}; preview is {current}")]
    UnknownPreviewBase { base: String, current: String },
    #[error("tip moved under this commit: main is {current_sha}")]
    Conflict { current_sha: String },
    #[error("tip moved under this preview commit: preview is {current_sha}")]
    PreviewConflict { current_sha: String },
    #[error("no live version on main to preview from yet")]
    NoMainToPreview,
    #[error("cannot roll back to {target}: {reason}")]
    BadRollback {
        target: String,
        reason: &'static str,
    },
    #[error("repo already has commit {current_sha}")]
    AlreadyInitialized { current_sha: String },
    #[error("bad slug {0:?}")]
    BadSlug(String),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}
/// One exact-match edit that failed: its index into the request's `edits`,
/// the match count (0, or more than 1 without `replace_all`), and — for
/// zero matches — the file region the `old` text most resembles.
///
/// The shape mirrors Noite's `details.failures` entries, so the adapter
/// deserialises them directly instead of mapping a mirror struct.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditFailure {
    /// Index into the request's `edits` array (0-based).
    pub index: usize,
    /// Repo-relative path of the file the edit targeted.
    pub path: String,
    /// How many times `old` occurred in the base file.
    pub matches: usize,
    /// The best-matching window, for zero matches only.
    #[serde(default)]
    pub closest: Option<ClosestRegion>,
}

/// The file window a zero-match edit most resembles: 1-based inclusive
/// line numbers with the window rendered as numbered text (at most
/// [`MAX_CLOSEST_LINES`] lines, in `read_files` numbering).
///
/// The shape mirrors Noite's `details` closest window, so the adapter
/// deserialises it directly.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClosestRegion {
    /// First line of the window (1-based).
    pub start_line: u64,
    /// Last line shown (1-based, inclusive).
    pub end_line: u64,
    /// The window as `N│ line` text.
    pub text: String,
    /// The window matches `old` once whitespace is ignored: the fix is
    /// `line_edits`, not a retried exact edit.
    pub whitespace_only: bool,
}

/// Most lines [`ClosestRegion::text`] carries: the hint stays scannable.
pub const MAX_CLOSEST_LINES: usize = 15;

/// Every exact-match edit that failed in one commit, in request order.
#[derive(Debug, Clone)]
pub struct EditMismatches(pub Vec<EditFailure>);

impl std::fmt::Display for EditMismatches {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, failure) in self.0.iter().enumerate() {
            if i > 0 {
                write!(f, "; ")?;
            }
            write!(f, " {failure}")?;
        }
        Ok(())
    }
}

impl std::fmt::Display for EditFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.matches == 0 {
            write!(
                f,
                "edit {} in {:?} matched 0 times (need exactly 1, or set replace_all)",
                self.index, self.path,
            )?;
            if let Some(closest) = &self.closest {
                write!(
                    f,
                    "; closest lines {}-{}:\n{}",
                    closest.start_line, closest.end_line, closest.text,
                )?;
                if closest.whitespace_only {
                    write!(
                        f,
                        "\ndiffers only in whitespace; use line_edits lines {}-{} instead",
                        closest.start_line, closest.end_line,
                    )?;
                } else {
                    write!(
                        f,
                        "\nadjust `old` to match that text, or use line_edits lines {}-{}",
                        closest.start_line, closest.end_line,
                    )?;
                }
            }
            Ok(())
        } else {
            write!(
                f,
                "edit {} in {:?} matched {} times (need exactly 1, or set replace_all)",
                self.index, self.path, self.matches,
            )
        }
    }
}
