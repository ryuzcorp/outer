# Outer Studio in production

`studio.outer.now` is `apps/studio` on one Cello node, in a compose project of its own (`deploy/studio.compose.yaml`, `/srv/outer-studio` on the host). It shares nothing with Outer or Noite. The tunnel sends `studio.outer.now` and the artboard hosts `s01--artboard.outer.now` to `s32--artboard.outer.now` to `127.0.0.1:8092`.

All state (projects, sessions, every version of the worker) is in one R2 bucket. The local volume is a working copy: a new host with the same two env files serves the same projects. Picture and sound bytes ride the same bucket under the `studio-media/` prefix, through the worker's `MEDIA` binding — no second bucket to create.

## Release

```sh
deploy/release-studio.sh outer-vps
```

It needs a clean checkout of a commit on `main` whose `studio`, `studio-browser-a` and `studio-browser-b` CI jobs are green. The new version is uploaded, its database migrations run, then it is activated. Open tabs reconnect by themselves.

Migrations must be additive: the old version still serves while they run, and going back means running old code on the new schema.

## Go back

On the host, in `/srv/outer-studio`:

```sh
cello() {
    docker run --rm --network outer-studio_default --env-file studio.env \
        "$(docker compose -f studio.compose.yaml config --images)" "$@"
}
cello versions outer-studio
cello activate outer-studio=VERSION
```

An older version also brings back its own copy of `worker.env`.

## First install

1. Create an R2 bucket `outer-studio` with EU jurisdiction and an API token that can read and write objects in this bucket only.
2. On the host: `install -d -m 0700 /srv/outer-studio`, then `studio.env` and `worker.env` from `deploy/studio.env.example` and `deploy/studio.worker.env.example`, both `chmod 600`.
3. Run the release script.
4. Add the Studio lines of `deploy/cloudflared/config.yml` to `/etc/cloudflared/config.yml` and check them with `cloudflared tunnel --config /etc/cloudflared/config.yml ingress validate`. A restart of cloudflared interrupts every site and SSH for a moment. To avoid that, start a second one with the new file first (`systemd-run --unit=cloudflared-next …`), restart the service, then stop the second.
5. Set `OUTER_STUDIO_ORIGIN=https://studio.outer.now` in `/srv/outer/outer.env` and release Outer. Without it, Outer does not know the `studio` scope and nobody can sign in. Signed in to Outer means signed in to Studio: the same account, the same session, no extra click or consent. Studio's own sign-in goes straight back to Studio; its publish connection (`/outer/callback`) still shows the consent page as before.
6. For the code-mode tool: mint one shared secret and put the same value on both sides — `OUTER_STUDIO_SECRET` in `/srv/outer/outer.env` and `STUDIO_SECRET` in `/srv/outer-studio/worker.env` (`openssl rand -hex 32`, at least 32 characters) — and set `OUTER_RUNNER=ws://172.30.93.2:8080` in `/srv/outer/outer.env`. Outer's release uploads the runner code to `/srv/outer/runner` and starts the jailed `runner` compose service itself (a missing or failed runner never blocks Outer's start; a run then answers that it is unreachable). A mismatched secret answers 401 and the tool refuses, naming the operator fix.

## Who may use it

`OUTER_STUDIO_ACCOUNTS` in `/srv/outer/outer.env`: Outer account ids, or `*`. Unset admits nobody. The allowlist lives only in Outer; Studio has none. Removing an id stops that account's next `/oauth/account` check, and its open tabs sign out within a minute after the release.

## Look at it

```sh
docker compose -f /srv/outer-studio/studio.compose.yaml logs --tail 100
curl -s http://127.0.0.1:8092/.well-known/cello/health
```
