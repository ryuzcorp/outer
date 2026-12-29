# Second copy of customer data

Everything customer apps store is in one place on the server: the
`outer-noite` bucket and Noite's data volume. `backup.sh` copies both, plus
the operator files, to a separate R2 bucket every hour as an encrypted restic
snapshot. The apps keep running. Snapshots are kept for 15 days, then one a
week for 8 weeks. Restoring is in [RESTORE.md](../RESTORE.md), sections 8
and 9.

Outer's own database and Studio's projects already live in R2 and are not
part of this.

## Setup

1. Create an R2 bucket and add bucket **locks** (not lifecycle rules), so a
   stolen key cannot destroy the copy: `data/` and `snapshots/` for 14 days,
   `keys/` and `config` without an end.
2. Create an R2 key that can read and write that bucket only, and a restic
   password (`openssl rand -base64 32`). Keep both with the break-glass
   secrets.
3. On the server:

   ```sh
   install -d -m 0700 /srv/outer-backup
   install -m 0600 backup.env.example /srv/outer-backup/backup.env   # fill it in
   install -m 0755 backup.sh restore.sh lib.sh /srv/outer-backup/
   install -m 0644 systemd/* /etc/systemd/system/
   docker run --rm --env-file /srv/outer-backup/backup.env RESTIC_IMAGE init   # the pin in lib.sh
   systemctl daemon-reload
   systemctl enable --now outer-backup.timer outer-backup-daily.timer
   ```

4. Run it once: `systemctl start outer-backup-daily; journalctl -u outer-backup-daily`.

## When something fails

`deploy/uptime` mails the operator when no snapshot landed for 3 hours or no
check passed for 36. Start with `journalctl -u outer-backup -u outer-backup-daily`.

- `the bucket never held still`: nothing was saved; the next hour tries again.
- `restic check` failed: the copy may be damaged. Do not prune; try a restore
  of the newest snapshot right away.
- `Remove(...) failed` during a prune: the lock refused a delete. The copy is
  fine and a later prune removes the file.
