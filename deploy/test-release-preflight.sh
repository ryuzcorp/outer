#!/usr/bin/env bash
#
# Fail-before test for deploy/release.sh's preflight gate: stub the ssh and
# engine binaries on PATH, run release.sh against a scratch git repo, and
# assert a failing `check-config` aborts the release before any prod-changing
# step (no scp upload, no rollout heredoc, so no release-backup/handoff).
#
#   bash deploy/test-release-preflight.sh
#
# RELEASE_SH points at the script under test (default: this repo's
# deploy/release.sh); HEAD's copy fails case 1 (it has no preflight).
# STUB_KEEP=1 keeps the scratch dir for inspection.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RELEASE_SH="${RELEASE_SH:-$SCRIPT_DIR/release.sh}"
TMP="$(mktemp -d)"
trap '[[ "${STUB_KEEP:-0}" == 1 ]] || rm -rf "$TMP"' EXIT
BIN="$TMP/bin"
LOG="$TMP/log"
mkdir -p "$BIN" "$LOG"

# --- stubs ---------------------------------------------------------------
# ssh: log every call; fake the prod migration query (no rows); the
# check-config one-off exits $STUB_CHECK_CONFIG_EXIT and the podman retag
# exits $STUB_RETAG_EXIT; everything else exits 0 without executing (the
# rollout heredoc is recorded, never run).
cat >"$BIN/ssh" <<'STUB'
#!/usr/bin/env bash
n=0
while [[ -e "$STUB_LOG/stdin-$n.bin" ]]; do n=$((n + 1)); done
if [ ! -t 0 ]; then cat >"$STUB_LOG/stdin-$n.bin"; else : >"$STUB_LOG/stdin-$n.bin"; fi
printf 'SSH: %s\n' "$*" >>"$STUB_LOG/ssh.log"
case "$*" in
*sqlite3*) exit 0 ;;
*outer.sqlite*) exit "${STUB_DB_EXISTS:-1}" ;;
*check-config*) exit "${STUB_CHECK_CONFIG_EXIT:-0}" ;;
*docker\ tag\ localhost*) exit "${STUB_RETAG_EXIT:-0}" ;;
*) exit 0 ;;
esac
STUB
# scp: log and succeed. Engines: log and succeed (save streams nothing; the
# pipe still exercises the `save | ssh load` shape).
cat >"$BIN/scp" <<'STUB'
#!/usr/bin/env bash
printf 'SCP: %s\n' "$*" >>"$STUB_LOG/scp.log"
STUB
cat >"$BIN/docker" <<'STUB'
#!/usr/bin/env bash
printf 'DOCKER: %s\n' "$*" >>"$STUB_LOG/engine.log"
exit 0
STUB
# gh: log every call; `auth status` succeeds; the workflow-runs endpoint
# emits one run bound to the fixture HEAD (unless GH_RUNS_JSON points at a
# canned payload, or GH_RUNS_HEAD_SHA/GH_RUN_BRANCH/GH_RUN_EVENT override
# the row for the wrong-source case); jobs endpoints cat "$GH_JOBS_JSON".
# GH_FIX points at the scratch repo so the stub can read its HEAD.
cat >"$BIN/gh" <<'STUB'
#!/usr/bin/env bash
printf 'GH: %s\n' "$*" >>"$STUB_LOG/gh.log"
if [[ "$1 $2" == "auth status" ]]; then exit 0; fi
case "$*" in
*/actions/workflows/*/runs*)
    if [[ -n "${GH_RUNS_JSON:-}" ]]; then cat "$GH_RUNS_JSON"; exit 0; fi
    sha="${GH_RUNS_HEAD_SHA:-$(git -C "$GH_FIX" rev-parse HEAD)}"
    printf '{"workflow_runs":[{"id":123,"head_sha":"%s","head_branch":"%s","event":"%s","run_attempt":%s,"status":"completed","conclusion":"%s"}]}\n' \
        "$sha" "${GH_RUN_BRANCH:-main}" "${GH_RUN_EVENT:-push}" "${GH_RUN_ATTEMPT:-1}" "${GH_RUN_CONCLUSION:-success}"
    ;;
*/jobs*)
    cat "$GH_JOBS_JSON"
    ;;
*) exit 0 ;;
esac
STUB
sed 's/DOCKER:/PODMAN:/' "$BIN/docker" >"$BIN/podman-stub"
chmod +x "$BIN/ssh" "$BIN/scp" "$BIN/docker" "$BIN/gh" "$BIN/podman-stub"
cp "$BIN/gh" "$BIN/gh-stub"

export STUB_LOG="$LOG"
# Hermetic PATH: symlinks to exactly the real tools the test and release.sh
# need (gh is the stub above, never the workstation's), so a workstation
# podman/docker can never leak in and the cases control engine presence by
# installing stubs.
for tool in bash git sha384sum cut grep sed head mktemp rm mkdir chmod cp cat dirname sort jq; do
    # `type -P` finds the PATH binary even when the invoking shell shadows
    # the name with a function/builtin (`command -v` would print the bare
    # name and create a self-loop symlink under an embedded bash).
    ln -s "$(type -P "$tool")" "$BIN/$tool"
done
export PATH="$BIN"

# --- scratch repo (release.sh refuses a dirty tree and reads HEAD) --------
FIX="$TMP/fixture"
mkdir -p "$FIX"
git -C "$FIX" init -q
git -C "$FIX" -c user.email=t@t -c user.name=t commit -q --allow-empty -m fixture
fail() {
    echo "test-release-preflight: FAIL: $1" >&2
    sed 's/^/  release-err: /' "$LOG/err.log" >&2 || true
    exit 1
}

# $1: comma-separated stubs to install ("docker", "docker,podman").
reset_case() {
    rm -f "$LOG"/ssh.log "$LOG"/scp.log "$LOG"/engine.log "$LOG"/gh.log "$LOG"/stdin-*.bin "$LOG"/out.log "$LOG"/err.log
    rm -f "$BIN/podman"
    if [[ "$1" == *podman* ]]; then cp "$BIN/podman-stub" "$BIN/podman"; fi
    if [[ ! -x "$BIN/gh" ]]; then cp "$BIN/gh-stub" "$BIN/gh"; fi
    chmod +x "$BIN/ssh" "$BIN/scp" "$BIN/docker" "$BIN/gh"
    if [[ -f "$BIN/podman" ]]; then chmod +x "$BIN/podman"; fi
    unset OUTER_ENGINE || true
    unset OUTER_RELEASE_UNVERIFIED || true
    unset GH_RUNS_JSON GH_RUNS_HEAD_SHA GH_RUN_BRANCH GH_RUN_EVENT GH_RUN_ATTEMPT GH_RUN_CONCLUSION
    export GH_FIX="$FIX" GH_JOBS_JSON="$TMP/jobs-green.json"
    export STUB_CHECK_CONFIG_EXIT=0 STUB_RETAG_EXIT=0 STUB_DB_EXISTS=1
}

run_release() {
    (cd "$FIX" && bash "$RELEASE_SH" fake-target </dev/null >"$LOG/out.log" 2>"$LOG/err.log"; echo "$?")
}

run_release_fresh() {
    (cd "$FIX" && bash "$RELEASE_SH" fake-target --fresh-install </dev/null >"$LOG/out.log" 2>"$LOG/err.log"; echo "$?")
}

# --- CI gate fixtures (release.sh refuses a commit without green CI) -------
# The gate binds to the `ci` workflow's latest push-to-main run for HEAD
# (the gh stub emits that row from the fixture HEAD) and reads the jobs of
# its latest attempt from $GH_JOBS_JSON. Every required job (rust, docs,
# shell and all four Noite contract jobs) must be completed/success: a
# missing, pending, failed or skipped job refuses. The scratch repo
# gets a fake origin so the on-origin/main check passes, and reset_case
# selects the green jobs file, so cases 1-12 run the real gate path; the
# CI cases below swap it.
git init -q --bare "$TMP/origin.git"
git -C "$FIX" remote add origin "$TMP/origin.git"
git -C "$FIX" -c user.email=t@t -c user.name=t push -q origin HEAD:refs/heads/main
cat >"$TMP/jobs-green.json" <<'JSON'
{
  "total_count": 7,
  "jobs": [
    {"name": "rust", "status": "completed", "conclusion": "success"},
    {"name": "docs", "status": "completed", "conclusion": "success"},
    {"name": "shell", "status": "completed", "conclusion": "success"},
    {"name": "noite-contract", "status": "completed", "conclusion": "success"},
    {"name": "noite-edge-contract", "status": "completed", "conclusion": "success"},
    {"name": "noite-app-contract", "status": "completed", "conclusion": "success"},
    {"name": "noite-publish-gate-contract", "status": "completed", "conclusion": "success"}
  ]
}
JSON
cat >"$TMP/jobs-pending.json" <<'JSON'
{
  "total_count": 7,
  "jobs": [
    {"name": "rust", "status": "in_progress", "conclusion": null},
    {"name": "docs", "status": "completed", "conclusion": "success"},
    {"name": "shell", "status": "completed", "conclusion": "success"},
    {"name": "noite-contract", "status": "completed", "conclusion": "success"},
    {"name": "noite-edge-contract", "status": "completed", "conclusion": "success"},
    {"name": "noite-app-contract", "status": "completed", "conclusion": "success"},
    {"name": "noite-publish-gate-contract", "status": "completed", "conclusion": "success"}
  ]
}
JSON
cat >"$TMP/jobs-failed.json" <<'JSON'
{
  "total_count": 7,
  "jobs": [
    {"name": "rust", "status": "completed", "conclusion": "success"},
    {"name": "docs", "status": "completed", "conclusion": "success"},
    {"name": "shell", "status": "completed", "conclusion": "failure"},
    {"name": "noite-contract", "status": "completed", "conclusion": "success"},
    {"name": "noite-edge-contract", "status": "completed", "conclusion": "success"},
    {"name": "noite-app-contract", "status": "completed", "conclusion": "success"},
    {"name": "noite-publish-gate-contract", "status": "completed", "conclusion": "success"}
  ]
}
JSON
cat >"$TMP/jobs-missing.json" <<'JSON'
{
  "total_count": 2,
  "jobs": [
    {"name": "rust", "status": "completed", "conclusion": "success"},
    {"name": "docs", "status": "completed", "conclusion": "success"}
  ]
}
JSON
cat >"$TMP/jobs-missing-hosted.json" <<'JSON'
{
  "total_count": 6,
  "jobs": [
    {"name": "rust", "status": "completed", "conclusion": "success"},
    {"name": "docs", "status": "completed", "conclusion": "success"},
    {"name": "shell", "status": "completed", "conclusion": "success"},
    {"name": "noite-contract", "status": "completed", "conclusion": "success"},
    {"name": "noite-edge-contract", "status": "completed", "conclusion": "success"},
    {"name": "noite-publish-gate-contract", "status": "completed", "conclusion": "success"}
  ]
}
JSON
cat >"$TMP/jobs-skipped-hosted.json" <<'JSON'
{
  "total_count": 7,
  "jobs": [
    {"name": "rust", "status": "completed", "conclusion": "success"},
    {"name": "docs", "status": "completed", "conclusion": "success"},
    {"name": "shell", "status": "completed", "conclusion": "success"},
    {"name": "noite-contract", "status": "completed", "conclusion": "success"},
    {"name": "noite-edge-contract", "status": "completed", "conclusion": "success"},
    {"name": "noite-app-contract", "status": "completed", "conclusion": "success"},
    {"name": "noite-publish-gate-contract", "status": "completed", "conclusion": "skipped"}
  ]
}
JSON
cat >"$TMP/jobs-rerun-red.json" <<'JSON'
{
  "total_count": 7,
  "jobs": [
    {"name": "rust", "status": "in_progress", "conclusion": null},
    {"name": "docs", "status": "completed", "conclusion": "success"},
    {"name": "shell", "status": "completed", "conclusion": "cancelled"},
    {"name": "noite-contract", "status": "completed", "conclusion": "success"},
    {"name": "noite-edge-contract", "status": "completed", "conclusion": "success"},
    {"name": "noite-app-contract", "status": "completed", "conclusion": "success"},
    {"name": "noite-publish-gate-contract", "status": "completed", "conclusion": "success"}
  ]
}
JSON
cat >"$TMP/jobs-malformed.json" <<'JSON'
{
  "total_count": 0
}
JSON
reset_case "docker,podman"
export STUB_CHECK_CONFIG_EXIT=1
code="$(run_release)"
[[ "$code" != 0 ]] || fail "failing check-config exited 0 (expected abort)"
grep -q "check-config" "$LOG/ssh.log" || fail "preflight check-config never ran"
[[ ! -f "$LOG/scp.log" ]] || fail "scp upload ran after a failed preflight"
if grep -q "bash -s" "$LOG/ssh.log"; then fail "rollout ran after a failed preflight"; fi
grep -q "prod untouched" "$LOG/err.log" || fail "abort message does not say prod is untouched"
echo "case 1 ok: failed check-config aborts before scp/rollout (exit $code)"

# --- case 2: passing check-config proceeds, in order -----------------------
reset_case "docker,podman"
code="$(run_release)"
[[ "$code" == 0 ]] || fail "passing check-config exited $code"
pre="$(grep -n "check-config" "$LOG/ssh.log" | head -n1 | cut -d: -f1 || true)"
roll="$(grep -n "bash -s" "$LOG/ssh.log" | head -n1 | cut -d: -f1 || true)"
[[ -n "$pre" && -n "$roll" && "$pre" -lt "$roll" ]] || fail "preflight did not precede the rollout"
grep "check-config" "$LOG/ssh.log" | grep -q -- "--pull=never" || fail "preflight run lacks --pull=never"
grep -l "handoff_to" "$LOG"/stdin-*.bin >/dev/null || fail "rollout heredoc missing handoff_to"
grep -l "release-backup" "$LOG"/stdin-*.bin >/dev/null || fail "rollout heredoc missing release-backup"
echo "case 2 ok: passing check-config proceeds to upload then rollout (exit 0)"

# --- case 3: invalid engine refuses ----------------------------------------
reset_case "docker"
export OUTER_ENGINE=bogus
code="$(run_release)"
[[ "$code" != 0 ]] || fail "OUTER_ENGINE=bogus exited 0"
grep -q "OUTER_ENGINE=bogus" "$LOG/err.log" || fail "invalid engine message names no value"
[[ ! -f "$LOG/engine.log" ]] || fail "an engine ran despite an invalid OUTER_ENGINE"
echo "case 3 ok: invalid OUTER_ENGINE refuses"

# --- case 4: explicit engine absent from PATH refuses -----------------------
reset_case "docker"
export OUTER_ENGINE=podman
code="$(run_release)"
[[ "$code" != 0 ]] || fail "missing podman engine exited 0"
grep -q "OUTER_ENGINE=podman is not on PATH" "$LOG/err.log" || fail "missing engine message unclear"
echo "case 4 ok: explicit engine absent from PATH refuses"

# --- case 5: auto keeps today's behaviour (podman first, else docker) ------
reset_case "docker,podman"
code="$(run_release)"
[[ "$code" == 0 ]] || fail "auto with both engines exited $code"
head -n1 "$LOG/engine.log" | grep -q "^PODMAN: build" || fail "auto did not prefer podman"
reset_case "docker"
code="$(run_release)"
[[ "$code" == 0 ]] || fail "auto with docker only exited $code"
head -n1 "$LOG/engine.log" | grep -q "^DOCKER: build" || fail "auto did not fall back to docker"
echo "case 5 ok: auto prefers podman, falls back to docker"

# --- case 6: podman images are retagged before the preflight ---------------
# A podman build arrives on the host as localhost/outer:<sha>; release.sh
# must retag it to the plain name in its own ssh step before the preflight's
# `docker run … outer:<sha>` (the rollout heredoc is too late).
reset_case "docker,podman"
code="$(run_release)"
[[ "$code" == 0 ]] || fail "podman pass-through exited $code"
head -n1 "$LOG/engine.log" | grep -q "^PODMAN: build" || fail "case 6 did not build with podman"
tag="$(grep -n "docker tag.*localhost/outer" "$LOG/ssh.log" | head -n1 | cut -d: -f1 || true)"
pre6="$(grep -n "check-config" "$LOG/ssh.log" | head -n1 | cut -d: -f1 || true)"
[[ -n "$tag" && -n "$pre6" && "$tag" -lt "$pre6" ]] || fail "retag did not precede the preflight"
echo "case 6 ok: podman image retagged before check-config (exit 0)"

# --- case 7: a failed podman retag aborts before check-config ---------------
# The retag is required on the podman path (set -e, no swallowing): a stale
# outer:<sha> must never reach the preflight.
reset_case "docker,podman"
export STUB_RETAG_EXIT=1
code="$(run_release)"
[[ "$code" != 0 ]] || fail "failed retag exited 0 (expected abort)"
grep -q "docker tag.*localhost/outer" "$LOG/ssh.log" || fail "retag never ran"
if grep -q "check-config" "$LOG/ssh.log"; then fail "check-config ran after a failed retag"; fi
echo "case 7 ok: failed retag aborts before check-config (exit $code)"

# --- case 8: compose and preflight agree on the outer service ---------------
# The outer service must keep its identity (a past edit dropped
# `restart`), and the preflight's `-v` set must equal the compose `outer`
# volumes (modes ignored) with every mount read-only, so the two can't drift.
outer_service="$(awk '/^  [a-z-]+:$/ { inside = ($1 == "outer:") } inside' "$SCRIPT_DIR/compose.yaml")"
for key in "restart: unless-stopped" "pull_policy: never" "stop_grace_period:"; do
    grep -q "$key" <<<"$outer_service" || fail "compose.yaml's outer service lost '$key'"
done
compose_vols="$(grep -o -- '- /srv/outer/[^ :]*:[^ :]*' <<<"$outer_service" | sed 's/^- //; s/:\(ro\|rw\)$//' | sort -u)"
preflight_line="$(grep -- 'check-config' "$RELEASE_SH" || true)"
preflight_vols="$(echo "$preflight_line" | grep -o -- '-v /srv/outer/[^ ]*' | sed 's/^-v //; s/:\(ro\|rw\)$//' | sort -u)"
[[ -n "$preflight_vols" ]] || fail "no preflight -v mounts found in $RELEASE_SH"
[[ "$compose_vols" == "$preflight_vols" ]] || fail "compose volumes != preflight mounts: [$compose_vols] vs [$preflight_vols]"
if echo "$preflight_line" | grep -o -- '-v /srv/outer/[^ ]*' | grep -vq ':ro$'; then fail "a preflight mount is not read-only"; fi
grep -q -- '- /run/edge-auth:/run/edge-auth' "$SCRIPT_DIR/compose.yaml" || fail "compose.yaml lost the edge-auth mount"
grep -q -- '-v /run/edge-auth:/run/edge-auth' "$RELEASE_SH" || fail "release.sh lost the edge-auth mount"
grep -q -- '-v /run/edge-auth:/run/edge-auth' "$SCRIPT_DIR/handoff.sh" || fail "handoff.sh lost the edge-auth mount"
echo "case 8 ok: compose and preflight agree on service identity and mounts"
# --- case 9: --fresh-install refuses when the remote DB exists --------------
# A fresh release over live state would orphan it: the DB-absent gate is the
# whole point of the flag, so it runs before any build output matters and
# aborts before scp or the rollout.
reset_case "docker,podman"
export STUB_DB_EXISTS=0
code="$(run_release_fresh)"
[[ "$code" != 0 ]] || fail "fresh-install over an existing DB exited 0 (expected refuse)"
grep -q "outer.sqlite exists" "$LOG/err.log" || fail "fresh-install refusal names no DB path"
[[ ! -f "$LOG/scp.log" ]] || fail "scp upload ran after a refused fresh-install"
if grep -q "bash -s" "$LOG/ssh.log"; then fail "rollout ran after a refused fresh-install"; fi
echo "case 9 ok: --fresh-install refuses when the remote DB exists (exit $code)"

# --- case 10: --fresh-install proceeds on a wiped box, skipping the gate ----
# No migration query runs (there is no DB to read); the preflight still
# runs, uploads still happen, and the rollout brings compose up directly
# instead of a handoff (no old container to drain).
reset_case "docker,podman"
export STUB_DB_EXISTS=1
code="$(run_release_fresh)"
[[ "$code" == 0 ]] || fail "fresh-install on a wiped box exited $code"
if grep -q "sqlite3" "$LOG/ssh.log"; then fail "migration gate ran on --fresh-install"; fi
grep -q "check-config" "$LOG/ssh.log" || fail "preflight check-config never ran on --fresh-install"
[[ -f "$LOG/scp.log" ]] || fail "uploads never ran on --fresh-install"
fresh_rollout="$(grep -l "FRESH_INSTALL" "$LOG"/stdin-*.bin 2>/dev/null || true)"
[[ -n "$fresh_rollout" ]] || fail "rollout heredoc missing on --fresh-install"
fresh_line="$(grep -n 'FRESH_INSTALL" == 1' "$fresh_rollout" | head -n1 | cut -d: -f1 || true)"
up_line="$(grep -n "compose.yaml up -d" "$fresh_rollout" | head -n1 | cut -d: -f1 || true)"
hand_line="$(grep -n 'handoff_to "outer' "$fresh_rollout" | head -n1 | cut -d: -f1 || true)"
[[ -n "$fresh_line" && -n "$up_line" && -n "$hand_line" && "$fresh_line" -lt "$up_line" && "$up_line" -lt "$hand_line" ]] \
    || fail "rollout does not compose-up first on the fresh branch (fresh=$fresh_line up=$up_line handoff=$hand_line)"
# The fresh branch must record the new image before compose reads release.env.
rec_line=""
while IFS=: read -r n _; do
    if (( n > fresh_line )); then rec_line="$n"; break; fi
done < <(grep -n 'record_image "outer:' "$fresh_rollout")
[[ -n "$rec_line" && "$rec_line" -lt "$up_line" ]] \
    || fail "fresh branch starts compose before recording the new image (record=$rec_line up=$up_line)"
echo "case 10 ok: --fresh-install skips the gate and composes up directly (exit 0)"

# --- case 11: an unknown second arg refuses ---------------------------------
reset_case "docker"
code="$(cd "$FIX" && bash "$RELEASE_SH" fake-target --bogus </dev/null >"$LOG/out.log" 2>"$LOG/err.log"; echo "$?")"
[[ "$code" != 0 ]] || fail "unknown flag exited 0 (expected refuse)"
grep -q "usage:" "$LOG/err.log" || fail "unknown flag prints no usage"
[[ ! -f "$LOG/ssh.log" ]] || fail "ssh ran after an unknown flag"
echo "case 11 ok: unknown second arg refuses before any ssh (exit $code)"

# --- case 12: tunnel-only rollout (no 443/TLS/origin-pull, no refresh) -----
# The rollout heredoc must not gate on the Origin CA files, must not mention
# the deleted refresh units, and the scp upload must carry firewall.nft.
reset_case "docker,podman"
code="$(run_release)"
[[ "$code" == 0 ]] || fail "tunnel pass-through exited $code"
rollout12="$(grep -l "FRESH_INSTALL" "$LOG"/stdin-*.bin 2>/dev/null || true)"
[[ -n "$rollout12" ]] || fail "rollout heredoc missing on tunnel case"
if grep -E -q "origin\.pem|origin-pull|firewall-refresh|:443|mTLS" "$rollout12"; then fail "rollout still references direct ingress"; fi
grep -q "firewall.nft" "$LOG/scp.log" || fail "scp upload lacks firewall.nft"
if grep -q "firewall-refresh" "$LOG/scp.log"; then fail "scp upload still carries firewall-refresh units"; fi
echo "case 12 ok: rollout is tunnel-only (exit 0)"

# --- case 13: green CI passes the gate --------------------------------------
# Cases 1-12 already run this path via reset_case's green fixture; this pins
# it: the release proceeds to upload and rollout.
reset_case "docker,podman"
code="$(run_release)"
[[ "$code" == 0 ]] || fail "green CI exited $code"
[[ -f "$LOG/scp.log" ]] || fail "uploads never ran on green CI"
echo "case 13 ok: green CI passes the gate (exit 0)"

# --- case 14: a pending job refuses -----------------------------------------
reset_case "docker,podman"
export GH_JOBS_JSON="$TMP/jobs-pending.json"
code="$(run_release)"
[[ "$code" != 0 ]] || fail "pending CI exited 0 (expected refuse)"
grep -q "CI check 'rust' is still in_progress" "$LOG/err.log" || fail "pending refusal does not name the stuck check"
[[ ! -f "$LOG/scp.log" ]] || fail "scp upload ran after a refused CI gate"
echo "case 14 ok: pending CI refuses before any upload (exit $code)"

# --- case 15: a failed job refuses ------------------------------------------
reset_case "docker,podman"
export GH_JOBS_JSON="$TMP/jobs-failed.json"
code="$(run_release)"
[[ "$code" != 0 ]] || fail "failed CI exited 0 (expected refuse)"
grep -q "CI check 'shell' concluded 'failure'" "$LOG/err.log" || fail "failed refusal does not name the failed check"
[[ ! -f "$LOG/scp.log" ]] || fail "scp upload ran after a refused CI gate"
echo "case 15 ok: failed CI refuses before any upload (exit $code)"

# --- case 16: the gate reads the latest attempt -------------------------------
# A rerun supersedes earlier attempts: with run_attempt=2 green, the release
# must query that attempt's jobs and pass.
reset_case "docker,podman"
export GH_RUN_ATTEMPT=2
code="$(run_release)"
[[ "$code" == 0 ]] || fail "rerun-green CI exited $code"
grep -q "attempts/2/jobs" "$LOG/gh.log" || fail "gate did not read the latest attempt's jobs"
echo "case 16 ok: latest attempt green passes (exit 0)"

# --- case 17: a missing job refuses ------------------------------------------
reset_case "docker,podman"
export GH_JOBS_JSON="$TMP/jobs-missing.json"
code="$(run_release)"
[[ "$code" != 0 ]] || fail "missing-job CI exited 0 (expected refuse)"
grep -q "CI check 'shell' has no run" "$LOG/err.log" || fail "missing refusal does not name the missing check"
[[ ! -f "$LOG/scp.log" ]] || fail "scp upload ran after a refused CI gate"
echo "case 17 ok: missing CI job refuses before any upload (exit $code)"

# --- case 18: the override skips the gate with a loud warning ------------------
reset_case "docker,podman"
export OUTER_RELEASE_UNVERIFIED=1
code="$(run_release)"
[[ "$code" == 0 ]] || fail "override exited $code"
grep -q "WARNING: releasing .* without green CI" "$LOG/err.log" || fail "override printed no loud warning"
[[ -f "$LOG/scp.log" ]] || fail "uploads never ran under the override"
echo "case 18 ok: OUTER_RELEASE_UNVERIFIED=1 warns and proceeds (exit 0)"

# --- case 19: missing gh refuses ------------------------------------------------
# The hermetic PATH carries only the gh stub; deleting it, the gate must say so.
# HEAD is still on the fake origin here, so the on-origin/main check passes first.
reset_case "docker,podman"
rm -f "$BIN/gh"
code="$(run_release)"
[[ "$code" != 0 ]] || fail "missing gh exited 0 (expected refuse)"
grep -q "'gh' is not on PATH" "$LOG/err.log" || fail "missing-gh refusal is unclear"
[[ ! -f "$LOG/scp.log" ]] || fail "scp upload ran after a refused CI gate"
echo "case 19 ok: missing gh refuses before any upload (exit $code)"

# --- case 20: HEAD not on origin/main refuses ------------------------------------
# A brand-new commit is on no remote branch, so CI cannot have run on it.
reset_case "docker,podman"
git -C "$FIX" -c user.email=t@t -c user.name=t commit -q --allow-empty -m unpushed
code="$(run_release)"
[[ "$code" != 0 ]] || fail "unpushed HEAD exited 0 (expected refuse)"
grep -q "not on origin/main" "$LOG/err.log" || fail "unpushed refusal names no origin problem"
[[ ! -f "$LOG/scp.log" ]] || fail "scp upload ran after a refused CI gate"
echo "case 20 ok: HEAD not on origin/main refuses before any upload (exit $code)"

# Case 20 left an unpushed commit behind; push it so the cases below run
# the gate past the on-origin/main check.
git -C "$FIX" -c user.email=t@t -c user.name=t push -q origin HEAD:refs/heads/main

# --- case 21: a malformed jobs payload refuses ------------------------------------
reset_case "docker,podman"
export GH_JOBS_JSON="$TMP/jobs-malformed.json"
code="$(run_release)"
[[ "$code" != 0 ]] || fail "malformed jobs exited 0 (expected refuse)"
grep -q "cannot read CI jobs" "$LOG/err.log" || fail "malformed refusal names no jobs problem"
[[ ! -f "$LOG/scp.log" ]] || fail "scp upload ran after a refused CI gate"
echo "case 21 ok: malformed jobs payload refuses before any upload (exit $code)"

# --- case 22: a run for another commit refuses --------------------------------------
# The runs query is filtered by head_sha, but the gate still verifies the row
# it got: a stale or foreign run must never release this commit.
reset_case "docker,podman"
export GH_RUNS_HEAD_SHA="0000000000000000000000000000000000000000"
code="$(run_release)"
[[ "$code" != 0 ]] || fail "wrong-source run exited 0 (expected refuse)"
grep -q "not a push of" "$LOG/err.log" || fail "wrong-source refusal names no head_sha problem"
[[ ! -f "$LOG/scp.log" ]] || fail "scp upload ran after a refused CI gate"
echo "case 22 ok: run for another commit refuses before any upload (exit $code)"

# --- case 23: a red rerun attempt refuses --------------------------------------------
# The gate reads the latest attempt, so a rerun that is still running
# (rust) and already cancelled (shell) refuses, naming both.
reset_case "docker,podman"
export GH_RUN_ATTEMPT=2 GH_JOBS_JSON="$TMP/jobs-rerun-red.json"
code="$(run_release)"
[[ "$code" != 0 ]] || fail "red-rerun CI exited 0 (expected refuse)"
grep -q "CI check 'rust' is still in_progress" "$LOG/err.log" || fail "rerun refusal does not name the pending job"
grep -q "CI check 'shell' concluded 'cancelled'" "$LOG/err.log" || fail "rerun refusal does not name the cancelled job"
[[ ! -f "$LOG/scp.log" ]] || fail "scp upload ran after a refused CI gate"
echo "case 23 ok: red rerun attempt refuses before any upload (exit $code)"

# --- case 24: successful jobs do not override a cancelled workflow -------
reset_case "docker,podman"
export GH_RUN_CONCLUSION=cancelled
code="$(run_release)"
[[ "$code" != 0 ]] || fail "cancelled workflow exited 0 (expected refuse)"
grep -q "CI workflow run .* has not completed successfully" "$LOG/err.log" || fail "workflow refusal is unclear"
[[ ! -f "$LOG/engine.log" && ! -f "$LOG/ssh.log" ]] || fail "release ran after a cancelled workflow"
echo "case 24 ok: cancelled workflow refuses before build or SSH (exit $code)"

# --- case 25: a missing hosted job refuses ----------------------------------
# All four Noite contract jobs are required: an attempt whose jobs list
# omits noite-app-contract (renamed, dropped or never scheduled) refuses
# by name, never passes on the remaining green jobs.
reset_case "docker,podman"
export GH_JOBS_JSON="$TMP/jobs-missing-hosted.json"
code="$(run_release)"
[[ "$code" != 0 ]] || fail "missing-hosted-job CI exited 0 (expected refuse)"
grep -q "CI check 'noite-app-contract' has no run" "$LOG/err.log" || fail "missing-hosted refusal does not name the missing check"
[[ ! -f "$LOG/scp.log" ]] || fail "scp upload ran after a refused CI gate"
echo "case 25 ok: missing hosted job refuses before any upload (exit $code)"

# --- case 26: a skipped hosted job refuses ----------------------------------
# Skipped is not accepted: a gated-off noite-publish-gate-contract (its
# image variable unset) must refuse by name, not slip the release through.
reset_case "docker,podman"
export GH_JOBS_JSON="$TMP/jobs-skipped-hosted.json"
code="$(run_release)"
[[ "$code" != 0 ]] || fail "skipped-hosted-job CI exited 0 (expected refuse)"
grep -q "CI check 'noite-publish-gate-contract' concluded 'skipped'" "$LOG/err.log" || fail "skipped-hosted refusal does not name the skipped check"
[[ ! -f "$LOG/scp.log" ]] || fail "scp upload ran after a refused CI gate"
echo "case 26 ok: skipped hosted job refuses before any upload (exit $code)"

echo "test-release-preflight: all cases passed"
