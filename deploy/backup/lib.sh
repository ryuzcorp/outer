# shellcheck shell=sh disable=SC2034,SC1090
# Shared by backup.sh and restore.sh, which source it. Secrets come from
# backup.env and reach the containers by name (`-e NAME`), so none shows up
# on a command line.
set -a
. "${BACKUP_ENV:-/srv/outer-backup/backup.env}"
set +a

STAGING=/var/lib/outer-backup/staging
NOITE_VOLUME=outer-noite_noite-data
RCLONE_IMAGE=docker.io/rclone/rclone:1.76.1@sha256:62dae32d3bf7a5d665b6bdb184ae8a154f94a4ef3481de0172d9f25768166134
RESTIC_IMAGE=docker.io/restic/restic:0.20.0@sha256:93999df80d4ac6cb148e82d2ef1fe6a81996f17ff535e772723538211b31555a
PYTHON_IMAGE=docker.io/library/python:3.13-alpine@sha256:2dafa4c95926379dcc636436837cce19e084c7c42cf65f141e011529febca06e

log() { printf '%s\n' "$*"; }
fail() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

# Three rclone remotes: `src:` is the live store, `dst:` where a restore goes
# (the live store unless backup.env says otherwise), `copy:` the backup
# bucket. Object metadata travels along and is kept in xattrs on disk. List
# version 2 is required: RustFS grows its version 1 markers until it refuses
# them.
export RCLONE_CONFIG=/dev/null RCLONE_METADATA=true RCLONE_USE_SERVER_MODTIME=true
export RCLONE_TRANSFERS=8 RCLONE_CHECKERS=16 RCLONE_FAST_LIST=true
remote() {
  export "RCLONE_CONFIG_$1_TYPE=s3" "RCLONE_CONFIG_$1_PROVIDER=Other" \
    "RCLONE_CONFIG_$1_ENDPOINT=$2" "RCLONE_CONFIG_$1_REGION=$3" \
    "RCLONE_CONFIG_$1_ACCESS_KEY_ID=$4" "RCLONE_CONFIG_$1_SECRET_ACCESS_KEY=$5" \
    "RCLONE_CONFIG_$1_NO_CHECK_BUCKET=true" "RCLONE_CONFIG_$1_LIST_VERSION=2"
}
SRC="src:$SRC_BUCKET"
DST="dst:${DST_BUCKET:-$SRC_BUCKET}"
COPY="copy:${RESTIC_REPOSITORY##*/}"
remote SRC "$SRC_ENDPOINT" us-east-1 "$SRC_ACCESS_KEY" "$SRC_SECRET_KEY"
remote DST "${DST_ENDPOINT:-$SRC_ENDPOINT}" us-east-1 \
  "${DST_ACCESS_KEY:-$SRC_ACCESS_KEY}" "${DST_SECRET_KEY:-$SRC_SECRET_KEY}"
copy_endpoint="${RESTIC_REPOSITORY#s3:}"
remote COPY "${copy_endpoint%/*}" auto "$AWS_ACCESS_KEY_ID" "$AWS_SECRET_ACCESS_KEY"
RCLONE_ENV="$(env | sed -n 's/^\(RCLONE_[A-Z_]*\)=.*/-e \1/p')"

# The limits keep a backup from slowing the apps down. `TARGET` is the
# directory a restore writes to.
tool() {
  docker run --rm --network host --cpus 2 --cpu-shares 512 \
    -v "$STAGING:$STAGING" ${TARGET:+-v "$TARGET:$TARGET"} "$@"
}
rclone() {
  # shellcheck disable=SC2086 # one `-e NAME` per word
  tool $RCLONE_ENV "$RCLONE_IMAGE" "$@"
}
restic() {
  tool -v /srv:/srv:ro -e RESTIC_REPOSITORY -e RESTIC_PASSWORD \
    -e AWS_ACCESS_KEY_ID -e AWS_SECRET_ACCESS_KEY "$RESTIC_IMAGE" "$@"
}
