#!/bin/sh
# Bring customer data back from the second copy, as root:
#
#   restore.sh <snapshot|latest> <empty-dir>          everything, into an empty bucket
#   restore.sh <snapshot|latest> <empty-dir> <app>    one stopped app, in place
#
# One app's older files over its newer ones would leave a mix that Cello
# reads as newer, so the app's folder becomes exactly what the snapshot
# holds. What was there is kept under `saved-aside/`.
set -eu
[ $# -ge 2 ] || { echo "usage: restore.sh <snapshot|latest> <empty-dir> [app]" >&2; exit 2; }
SNAPSHOT="$1"
TARGET="$(realpath "$2")"
APP="${3:-}"
# shellcheck source=deploy/backup/lib.sh disable=SC1091
. "$(dirname "$0")/lib.sh"
MIRROR="$TARGET$STAGING/mirror"

case "$APP" in *[!a-z0-9-]*) fail "$APP is not an app name" ;; esac
[ -z "$(ls -A "$TARGET")" ] || fail "$TARGET is not empty"

if [ -z "$APP" ]; then
  rclone mkdir "$DST" --s3-no-check-bucket=false
  found="$(rclone lsf "$DST" --max-depth 1)"
  [ -z "$found" ] || fail "$DST is not empty"
  restic restore "$SNAPSHOT" --target "$TARGET"
  [ -d "$MIRROR" ] || fail "snapshot $SNAPSHOT holds no bucket"
  rclone copy "$MIRROR" "$DST"
  rclone check "$MIRROR" "$DST"
  log "$DST matches the snapshot. The database, the key and the operator files:"
  log "  $TARGET$STAGING/host"
  log "  $TARGET/srv"
else
  restic restore "$SNAPSHOT" --target "$TARGET" --include "$STAGING/mirror/fleets/$APP"
  [ -d "$MIRROR/fleets/$APP" ] || fail "snapshot $SNAPSHOT holds no app $APP"
  aside="saved-aside/$(date -u +%Y%m%dT%H%M%SZ)/fleets/$APP"
  rclone copy "$DST/fleets/$APP" "$DST/$aside"
  rclone sync "$MIRROR/fleets/$APP" "$DST/fleets/$APP"
  rclone check "$MIRROR/fleets/$APP" "$DST/fleets/$APP"
  log "$APP matches the snapshot. What it held before: $DST/$aside"
fi
