#!/bin/sh
# Copy everything customer apps store to a second bucket, while they run:
# the store's bucket, Noite's database and key, and the operator files.
# Hourly; `--daily` also reads part of the copy back and removes old data.
#
# Why a copy of a moving bucket opens: Cello never changes a data file, it
# adds files and uploads a merged file before it deletes the ones it
# replaces. Only the small records that name the current writer change
# (`own.json`, `retired.json`). So a pass is good when nothing vanished under
# it and those records are the same afterwards.
set -eu
# shellcheck source=deploy/backup/lib.sh disable=SC1091
. "$(dirname "$0")/lib.sh"

install -d -m 0700 "$STAGING" "$STAGING/mirror" "$STAGING/host"
exec 9>"$STAGING/../lock"
flock -w 3000 9 || fail "another run is still going"

settled=
for pass in 1 2 3 4 5; do
  if rclone sync "$SRC" "$STAGING/mirror" --delete-after &&
    (cd "$STAGING/mirror" && find . -name own.json -o -name retired.json) |
      sed 's|^\./||' >"$STAGING/writers" &&
    rclone check "$SRC" "$STAGING/mirror" --files-from-raw "$STAGING/writers"; then
    settled=1
    break
  fi
  log "the bucket changed during pass $pass"
done
[ -n "$settled" ] || fail "the bucket never held still"

# Read-write: a database in WAL mode does not open from a read-only mount.
# `VACUUM INTO` writes one consistent copy without the free pages.
docker run --rm -i --network none --cpus 1 --cpu-shares 256 \
  -v "$NOITE_VOLUME:/noite" -v "$STAGING/host:/out" "$PYTHON_IMAGE" python3 - <<'PY'
import os, shutil, sqlite3

for name in os.listdir("/out"):
    os.remove(f"/out/{name}")
src = sqlite3.connect("/noite/noite.sqlite", timeout=30)
src.execute("VACUUM INTO '/out/noite.sqlite'")
copy = sqlite3.connect("/out/noite.sqlite")
assert copy.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
copy.close()
if os.path.exists("/noite/master.key"):
    shutil.copyfile("/noite/master.key", "/out/master.key")
PY

# Outer's own database has its own copy (deploy/RESTORE.md, 4).
restic backup --host outer-noite "$STAGING/mirror" "$STAGING/host" \
  /srv/outer /srv/outer-noite /srv/outer-studio \
  --exclude '/srv/**/*.sqlite*' --exclude '/srv/**/db-pre-*' --exclude '/srv/**/*.log'

# deploy/uptime mails when one of these gets old.
stamp() { rclone touch "$COPY/status/$1"; }
stamp snapshot

if [ "${1:-}" = "--daily" ]; then
  restic check --read-data-subset=5%
  # The bucket refuses deletes for 14 days, hence 15.
  restic forget --prune --keep-within 15d --keep-weekly 8
  stamp checked
fi
