# Production wipe runbook (native-backend deletion clean break)

Outer has no real users yet: production restarts from a wiped database,
a wiped bucket, and a fresh `outer.env`. There is no rollback after a
wipe — `OUTER_PREVIOUS_IMAGE` points at a build that cannot read the new
DB/snapshot, and the pre-wipe SQLite copy below is kept only until the
new prod has taken its first snapshot + backup cycle.

Do not run any of this until the build without the native backend is the
one being released (`docker/Dockerfile` carries no Cello pin; apps run on
the co-located Noite Managed Cloud instance, stack spec §6). Nothing here is automated
on purpose: every step is an explicit operator command.

## What gets deleted, what stays

Live state (verified against `config.rs`, `compose.yaml`, `store/*`):

- DB: `/srv/outer/data/outer.sqlite*` (`OUTER_DATA` → `/data` in the
  container, host-mounted at `/srv/outer/data`; `config.rs` joins
  `data_dir` + `"outer.sqlite"`).
- Handoff flag: `/srv/outer/data/handoff` (`handoff.sh` `HANDOFF_FILE`,
  `handoff.rs` `FLAG` under the data dir).
- Everything else under `/srv/outer/data` (platform git mirrors and other
  derived state; app fleets and builds are Noite's, in its own compose
  project and bucket). List first; keep the dir itself.
- Bucket `outer` (`OUTER_R2_BUCKET`, default `outer`): prefixes
  `outer/state/` (snapshot `outer.sqlite.zst` + `outer.sqlite.meta.json`
  + `owner.json` claim + `history/` release backups),
  `outer/exports/` (Pro code exports under `outer/exports/{slug}/`), and
  the legacy native prefixes `fleets/`, `git/` and `outer/backups/`
  (per-app D1 dumps) when present. No other bucket is used by Outer
  itself. Noite's own bucket and project data are wiped separately
  under `deploy/noite.compose.yaml`, not here.

Kept untouched:

- `/srv/outer/outer.env` — replaced beforehand with a FRESH copy from
  `deploy/outer.env.example` (fill blanks, `chmod 600`). Outer no longer
  reads any `CELLD_*` or `OUTER_CELLD_BIN` key; a fresh copy keeps the
  file free of dead config.
- `/srv/outer/release.env`, `/srv/outer/tls/` (review-logins),
  `/srv/outer/legal/` (the Terms and Privacy files plus the Stripe
  checkout notice — host-only, never in the repo; back them up, there is
  no other copy), the firewall units/table (`inet outer_fw`), and the
  tunnel (`/etc/cloudflared/`, cloudflared.service).

## Steps

1. Freeze: announce maintenance; refuse new deploys (set the handoff
   flag or stop the container after step 2). Record image tags:
   `grep -E 'OUTER_(PREVIOUS_)?IMAGE' /srv/outer/release.env`.
2. Safety copy (off-box, optional): 
   `sqlite3 /srv/outer/data/outer.sqlite ".backup '/root/outer-prewipe-$(date +%F).sqlite'"`.
   Keep until the new prod has snapshotted + backed up once.
3. Stop the world. Stop the compose service, and also `outer-next`, which a
   failed earlier handoff can leave running with the data mount and bucket
   access. (Noite's containers keep running; its projects are recreated on
   the hosted stack separately.) Stop here if any command fails:
   ```
   docker compose --env-file /srv/outer/release.env -f /srv/outer/compose.yaml stop -t 900 outer
   docker stop -t 900 outer-next 2>/dev/null || true
   docker ps --filter name=outer --format '{{.Names}}'   # must print nothing
   ```
4. Wipe the bucket (`outer`, via the S3-compatible endpoint in
   `OUTER_R2_ENDPOINT`; `EP` = that endpoint, credentials from the
   matching `OUTER_R2_*` keys):
   ```
   for p in fleets/ git/ outer/state/ outer/backups/ outer/exports/; do
     aws s3 rm --recursive --endpoint-url "$EP" "s3://outer/$p"
     aws s3 ls --endpoint-url "$EP" "s3://outer/$p"  # must list nothing
   done
   ```
5. Wipe host state. Everything under `/srv/outer/data` is state or derived
   from it: the DB, the handoff flag, and platform git mirrors/caches.
   Empty the directory itself; secrets (`/srv/outer/tls`, review-logins) and
   env live outside it:
   ```
   find /srv/outer/data -mindepth 1 -delete
   ls -A /srv/outer/data   # must print nothing
   ```

6. Cut the code: from a clean tree at the release commit,
   `deploy/release.sh <ssh-target> --fresh-install`. The flag requires
   the remote DB to be absent (refuses if it exists) and skips the
   migration-checksum gate, which cannot read a prod DB that does not
   exist; the rollout then brings the compose service up directly
   instead of a handoff. The preflight `check-config` still validates
   the fresh `outer.env` before anything changes prod.

7. Verify empty:
   - `/health` + `/ready` (200 once the fresh DB and bucket answer; the
     first snapshot writes a fresh `owner.json` claim under `outer/state/`).
   - `docs` tool lists the `cello` spellings throughout; `outer check-config` clean.
   - Create one scratch app through MCP/console (hosted on Noite), deploy
     it, load its page through the edge, then delete the app (exercises the
     platform delete path); confirm the Outer bucket prefixes above are
     empty again and the Noite project is gone.
   - Purge the Cloudflare cache for the test host if one was used.
