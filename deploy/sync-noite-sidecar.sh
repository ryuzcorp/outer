#!/usr/bin/env bash
# Explicit, atomic sync of the reviewed hosted-Noite sidecar compose file
# (deploy/noite.compose.yaml) to /srv/outer-noite/noite.compose.yaml.
#
# Never runs implicitly during deploy/release.sh: sidecar pin bumps require
# review, a passing pins check, and the host verification steps documented in
# deploy/NOITE-HEADLESS.md and deploy/NOITE.md.
#
# Usage:
#   deploy/sync-noite-sidecar.sh <ssh-target>

set -euo pipefail

TARGET="${1:?usage: deploy/sync-noite-sidecar.sh <ssh-target>}"
if [[ -n "${2:-}" ]]; then
    echo "sync-noite-sidecar.sh: usage: deploy/sync-noite-sidecar.sh <ssh-target>" >&2
    exit 1
fi

ROOT="$(git rev-parse --show-toplevel)"
cd "$ROOT"

[[ -z "$(git status --porcelain)" ]] || {
    echo "sync-noite-sidecar.sh: refusing a dirty tree (commit or stash first)" >&2
    exit 1
}

# Unconditional pin parity check before any SSH call (fail closed).
sh scripts/check-pins.sh

# Atomically stage to a temp file on the target host and rename into place
# (preserves 0644 mode and never truncates the live compose file mid-read).
# Does not restart the sidecar; follow deploy/NOITE-HEADLESS.md host checks.
ssh "$TARGET" 'test -d /srv/outer-noite' || {
    echo "sync-noite-sidecar.sh: /srv/outer-noite missing on $TARGET (provision per deploy/NOITE-HEADLESS.md first)" >&2
    exit 1
}

ssh "$TARGET" '
set -euo pipefail
tmp="$(mktemp /srv/outer-noite/.noite.compose.yaml.XXXXXX)"
trap '\''rm -f "$tmp"'\'' EXIT
cat >"$tmp"
chmod 0644 "$tmp"
mv -f "$tmp" /srv/outer-noite/noite.compose.yaml
trap - EXIT
' < deploy/noite.compose.yaml

echo "sync-noite-sidecar.sh: atomically synced deploy/noite.compose.yaml -> ${TARGET}:/srv/outer-noite/noite.compose.yaml (restart manually after host checks in deploy/NOITE-HEADLESS.md)"
