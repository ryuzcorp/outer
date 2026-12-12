//! Git subprocess helpers for the hosted commit path.
//!
//! Noite owns app repositories (stack spec §4.6): Outer never mirrors,
//! bundles or publishes a bare repo any more — the old store-backed
//! manifest sync (`GitConfig`/`GitSync`/`ensure_synced`/`publish`) was
//! deleted with the native backend. What remains is the local plumbing
//! the Noite commit materialisation (`platform::noite`) and the template
//! sync still run against scratch/sample repos: spawn git with a locked
//! env, a timeout, and its own process group so a timed-out step's
//! grandchildren die with it.

use std::process::Stdio;
use std::time::Duration;

use anyhow::Context as _;

/// Run git with an explicit env (no inherited HOME config), a timeout, and
/// its own process group so a timed-out step's grandchildren die with it.
pub(crate) async fn run_git(
    args: &[&str],
    env: &[(&str, &str)],
    timeout: Duration,
) -> anyhow::Result<String> {
    Ok(String::from_utf8_lossy(&run_git_inner(args, None, env, timeout).await?).into_owned())
}

/// [`run_git`] with raw stdout (blob bytes are not UTF-8).
pub(crate) async fn run_git_raw(
    args: &[&str],
    env: &[(&str, &str)],
    timeout: Duration,
) -> anyhow::Result<Vec<u8>> {
    run_git_inner(args, None, env, timeout).await
}

/// [`run_git`] with stdin bytes; returns raw stdout.
pub(crate) async fn run_git_stdin(
    args: &[&str],
    stdin: &[u8],
    env: &[(&str, &str)],
    timeout: Duration,
) -> anyhow::Result<Vec<u8>> {
    run_git_inner(args, Some(stdin.to_vec()), env, timeout).await
}

/// Locked-down env for git children that touch app content: start from
/// `env_clear` so platform secrets (`OUTER_*`, `AWS_*`, `STRIPE_*`, …)
/// never reach a process an app's gitattributes filters could steer, then
/// set only what git needs to run deterministically.
pub(crate) fn lock_tokio_git_env(cmd: &mut tokio::process::Command) {
    cmd.env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("LANG", "C.UTF-8")
        .env("HOME", "/nonexistent")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0");
}

async fn run_git_inner(
    args: &[&str],
    stdin: Option<Vec<u8>>,
    env: &[(&str, &str)],
    timeout: Duration,
) -> anyhow::Result<Vec<u8>> {
    use std::os::unix::process::CommandExt;

    fn kill_group(pid: u32) {
        unsafe {
            let _ = libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }

    let mut cmd = tokio::process::Command::new("git");
    cmd.args(args);
    lock_tokio_git_env(&mut cmd);
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.as_std_mut().process_group(0);
    let mut child = cmd.spawn().context("spawn git")?;
    let pid = child.id();
    let writer = match child.stdin.take() {
        Some(mut pipe) => {
            let input = stdin.unwrap_or_default();
            Some(tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = pipe.write_all(&input).await;
                let _ = pipe.shutdown().await;
            }))
        }
        None => None,
    };
    let result = tokio::time::timeout(timeout, child.wait_with_output()).await;
    #[cfg(unix)]
    if let Some(pid) = pid {
        kill_group(pid);
    }
    let output = result
        .map_err(|_| anyhow::anyhow!("git {args:?} timed out"))?
        .context("wait git")?;
    if let Some(writer) = writer {
        let _ = writer.await;
    }
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("git {args:?} exit {:?}\n{err}", output.status.code());
    }
    Ok(output.stdout)
}
