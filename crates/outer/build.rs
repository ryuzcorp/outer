// `sqlx::migrate!` embeds `migrations/` at compile time, but cargo only tracks
// Rust sources: a change that adds a migration file and nothing else reuses the
// cached build and ships a binary without it (0008 did exactly that on the
// release builder's cached target dir). Rebuild whenever the directory changes.
//
// `OUTER_GIT_SHA` bakes the build commit into the binary for `outer version`.
// The release image passes it as a build arg (the Docker stage has no `.git`,
// see `.dockerignore`); a local build reads it from git instead. Anything
// else (a tarball without git metadata) reports `unknown`.
fn main() {
    println!("cargo:rerun-if-changed=migrations");
    // Any explicit rerun-if line disables cargo's default rerun-on-any-change, so without this a new build-arg value on the release builder's cached target dir would keep the first release's sha.
    println!("cargo:rerun-if-env-changed=OUTER_GIT_SHA");
    println!("cargo:rustc-env=OUTER_GIT_SHA={}", git_sha());
    // A new commit must rebuild the sha: watch HEAD and the ref it points
    // at, when they exist (the release builder has neither, and a missing
    // `rerun-if-changed` path would rebuild every time). In a worktree
    // `.git` is a file pointing at the real dir, not the dir itself.
    if let Some(dir) = git_dir() {
        let head = dir.join("HEAD");
        if head.is_file() {
            println!("cargo:rerun-if-changed={}", head.display());
            if let Ok(raw) = std::fs::read_to_string(&head) {
                if let Some(target) = raw.strip_prefix("ref:").map(str::trim) {
                    let pointed = dir.join(target);
                    if pointed.is_file() {
                        println!("cargo:rerun-if-changed={}", pointed.display());
                    }
                }
            }
        }
    }
}

/// The repo's git dir: `../../.git` next to the workspace, or the dir a
/// worktree's `.git` file points at. `None` when there is no git metadata
/// (the release builder, a tarball).
fn git_dir() -> Option<std::path::PathBuf> {
    let dot_git = std::path::Path::new("../../.git");
    if dot_git.is_dir() {
        return Some(dot_git.to_path_buf());
    }
    let raw = std::fs::read_to_string(dot_git).ok()?;
    let pointed = raw.strip_prefix("gitdir:")?.trim();
    let dir = std::path::Path::new(pointed);
    let dir = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        dot_git.parent()?.join(dir)
    };
    dir.is_dir().then_some(dir)
}

fn git_sha() -> String {
    if let Ok(sha) = std::env::var("OUTER_GIT_SHA") {
        let sha = sha.trim().to_string();
        if !sha.is_empty() {
            return sha;
        }
    }
    if let Ok(out) = std::process::Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
    {
        if out.status.success() {
            let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !sha.is_empty() {
                return sha;
            }
        }
    }
    "unknown".to_string()
}
