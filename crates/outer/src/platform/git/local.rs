//! Input validators and caps shared by the code-read tools.
//!
//! Noite serves tree/file/search/history reads over its API (stack spec
//! §4.6); Outer no longer reads a local bare mirror, so the old
//! mirror-reading plumbing (`list_files`/`read_blob`/`grep_search`/`log`/
//! `show`…) was deleted with the native backend. What remains is what the
//! hosted callers still need before they ask Noite: path and sha shape
//! checks, the read caps the tool layer enforces, and the `UnknownRev`
//! error shape tool error mapping matches on.

/// Largest blob the code tools load: same ceiling as commit text files, so
/// a read can never hold more than a single commit file would.
pub const MAX_READ_BYTES: usize = 256 * 1024;
/// Most matches a code search returns (spec §8.2: `git grep` matches, ≤ 200).
pub const MAX_GREP_MATCHES: usize = 200;

/// Reject worktree escapes and git internals before a path reaches git, with
/// the same shape as the commit path rules: relative, no `..`, no `.git`,
/// ≤ 512 chars.
pub fn validate_read_path(path: &str) -> anyhow::Result<()> {
    anyhow::ensure!(!path.is_empty(), "path must not be empty");
    anyhow::ensure!(!path.starts_with('/'), "path {path:?} must be relative");
    anyhow::ensure!(
        !path.starts_with('-'),
        "path {path:?} must not start with `-`"
    );
    anyhow::ensure!(
        path.chars().count() <= 512,
        "path {path:?} exceeds 512 characters"
    );
    anyhow::ensure!(!path.contains('\0'), "path {path:?} holds a NUL byte");
    for part in path.split('/') {
        anyhow::ensure!(!part.is_empty(), "path {path:?} has an empty segment");
        anyhow::ensure!(part != ".", "path {path:?} must not contain `.`");
        anyhow::ensure!(part != "..", "path {path:?} must not contain `..`");
        anyhow::ensure!(part != ".git", "path {path:?} must not contain `.git`");
    }
    Ok(())
}

/// Accept only hex shas before they reach git: full (40) or abbreviated
/// (4+), so a `-` flag or shell metacharacter can never ride into
/// `rev-parse` or a `rev:path` spec.
pub fn validate_sha(rev: &str) -> anyhow::Result<()> {
    let ok = (4..=64).contains(&rev.len()) && rev.bytes().all(|b| b.is_ascii_hexdigit());
    anyhow::ensure!(ok, "rev {rev:?} is not a commit sha");
    Ok(())
}

/// A well-formed sha that names nothing on `main`: the caller's bug, not a
/// git failure. Carried inside an `anyhow::Error` so tools can answer
/// `not_found` while real git failures stay `internal`.
#[derive(Debug)]
pub struct UnknownRev(pub String);

impl std::fmt::Display for UnknownRev {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown commit {}", self.0)
    }
}

impl std::error::Error for UnknownRev {}

/// Whether `err` is an [`UnknownRev`].
pub fn is_unknown_rev(err: &anyhow::Error) -> bool {
    err.downcast_ref::<UnknownRev>().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_path_rejects_escapes_and_git_internals() {
        assert!(validate_read_path("pages/index.ts").is_ok());
        assert!(validate_read_path("").is_err());
        assert!(validate_read_path("/etc/passwd").is_err());
        assert!(validate_read_path("-rf").is_err());
        assert!(validate_read_path("../secret").is_err());
        assert!(validate_read_path("a/../b").is_err());
        assert!(validate_read_path("a//b").is_err());
        assert!(validate_read_path(".git/config").is_err());
        assert!(validate_read_path("a/.git/config").is_err());
    }

    #[test]
    fn sha_accepts_hex_only() {
        assert!(validate_sha(&"a".repeat(40)).is_ok());
        assert!(validate_sha("deadbeef").is_ok());
        assert!(validate_sha("abc").is_err());
        assert!(validate_sha("--upload-pack=touch pwn").is_err());
        assert!(validate_sha("zzzz").is_err());
    }

    #[test]
    fn unknown_rev_downcasts_only_itself() {
        let err = anyhow::Error::new(UnknownRev("deadbeef".to_string()));
        assert!(is_unknown_rev(&err));
        let other = anyhow::anyhow!("deadbeef blew up");
        assert!(!is_unknown_rev(&other));
    }
}
