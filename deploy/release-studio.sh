#!/usr/bin/env bash
#
# Outer Studio release: build apps/studio from HEAD, upload it to Studio's
# Cello node and switch over. deploy/STUDIO.md has the first install.
#
#   deploy/release-studio.sh <ssh-target>
#
# Refuses a dirty tree and a commit whose Studio jobs are not green on main.
# The new version is staged first, then its database migrations run, then it
# is activated, so a failed step leaves the old version serving. Migrations
# must be additive: the old version runs on them until the switch.
#
# Rollback: `cello versions` lists what is in the bucket and
# `cello activate outer-studio=<version>` serves it again (deploy/STUDIO.md).

set -euo pipefail
TARGET="${1:?usage: deploy/release-studio.sh <ssh-target>}"
cd "$(git rev-parse --show-toplevel)"

die() {
    echo "release-studio.sh: $1" >&2
    exit 1
}

[[ -z "$(git status --porcelain)" ]] || die "refusing a dirty tree (commit or stash first)"
SHA="$(git rev-parse HEAD)"
git merge-base --is-ancestor HEAD origin/main || die "HEAD is not on origin/main"

RUN="$(gh api "repos/{owner}/{repo}/actions/workflows/ci.yml/runs?branch=main&event=push&head_sha=$SHA&per_page=1" --jq '.workflow_runs[0].id // empty')"
[[ -n "$RUN" ]] || die "no CI run on main for $SHA"
JOBS="$(gh run view "$RUN" --json jobs --jq '.jobs[] | "\(.name) \(.conclusion)"')"
# A job CI skipped did not test this commit: release the one that changed Studio.
for job in studio studio-browser-a studio-browser-b; do
    grep -qx "$job success" <<<"$JOBS" || die "CI job $job is not green on $SHA"
done

bun install --frozen-lockfile
rm -rf apps/studio/dist
(cd apps/studio && ../../node_modules/.bin/vp build)
[[ -f apps/studio/dist/wrangler.json ]] || die "the build wrote no dist/wrangler.json"

# shellcheck disable=SC2029 # the commit id is meant to expand here
upload() {
    ssh "$TARGET" "rm -rf /srv/outer-studio/releases/$SHA && install -d /srv/outer-studio/releases/$SHA &&
        tar -C /srv/outer-studio/releases/$SHA --strip-components=1 -xzf -"
}

ssh "$TARGET" 'install -d -m 0700 /srv/outer-studio /srv/outer-studio/releases &&
    test -s /srv/outer-studio/studio.env && test -s /srv/outer-studio/worker.env' ||
    die "/srv/outer-studio is not set up on $TARGET (deploy/STUDIO.md)"
scp -q deploy/studio.compose.yaml "$TARGET:/srv/outer-studio/studio.compose.yaml"
tar -C apps/studio -czf - dist | upload

# shellcheck disable=SC2029 # as above
ssh "$TARGET" "bash -s -- $SHA" <<'REMOTE'
set -euo pipefail
SHA="$1"
cd /srv/outer-studio
compose() { docker compose -f studio.compose.yaml "$@"; }
IMAGE="$(compose config --images)"
# The one-off commands join the node's network: migrations run in the cell
# that owns the database, through the node.
cello() {
    docker run --rm --network outer-studio_default --env-file studio.env \
        -v "$PWD/releases/$SHA:/app:ro" -v "$PWD/worker.env:/worker.env:ro" "$IMAGE" "$@"
}

compose pull -q
compose up -d
VERSION="$(cello deploy /app --no-activate --secrets-file /worker.env --json | jq -er .version)"
healthy() { curl -fsS -m 5 -o /dev/null http://127.0.0.1:8092/.well-known/cello/health; }
if healthy; then
    cello d1 migrations apply studio /app
    cello activate "outer-studio=$VERSION"
else
    # First install: a node only joins once it has something to serve.
    cello activate "outer-studio=$VERSION"
    for _ in $(seq 60); do healthy && break || sleep 2; done
    cello d1 migrations apply studio /app
fi

# The node reads the active version every 30 seconds.
for _ in $(seq 60); do
    if curl -fsS -m 5 -o /dev/null -H 'Host: studio.outer.now' http://127.0.0.1:8092/ &&
        cello versions outer-studio --json |
        jq -se --arg version "$VERSION" 'any(.live and .serving.version == $version)' >/dev/null; then
        echo "studio serves $VERSION ($SHA)"
        # Keep the last three uploads; every version stays in the bucket.
        find releases -mindepth 1 -maxdepth 1 -printf '%T@ %p\n' | sort -rn | tail -n +4 | cut -d' ' -f2- | xargs -r rm -rf
        exit 0
    fi
    sleep 2
done
echo "release-studio.sh: $VERSION is active but the node does not serve it yet" >&2
exit 1
REMOTE
