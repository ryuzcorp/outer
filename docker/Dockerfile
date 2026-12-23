# syntax=docker/dockerfile:1
# The Outer image: one container on the VPS. `outer` is PID 1's only child
# (under tini) and owns the platform process:
#
#   outer (uid 0)       MCP, OAuth, console, edge-auth decisions, publish gate
#
# Apps do not run here: fleets, builds and deploys belong to the co-located
# Noite on the same host (stack spec §6 deletes Outer's native fleet/deploy
# backend and its Cello pin). Outer reaches Noite's loopback /api/v1 API and
# edge; the non-root `edge-connector` half runs from this same image
# (deploy/compose.yaml).
#
# outer serves plain HTTP on OUTER_LISTEN: the only ingress is the
# Cloudflare Tunnel (cloudflared on the host proxies to loopback).
# `outer version` prints this short sha (`release.sh` passes the HEAD it
# builds; a bare `docker build` without the arg reports `unknown`). No
# default commit is baked in: the value always names the built source.
ARG OUTER_GIT_SHA=unknown

# --- web site (website + dashboard) -------------------------------------------
# The platform host serves this static build for humans and agents; the MCP
# `docs` tool serves the same Markdown from `apps/website/docs/`. Installed
# with bun: npm's resolver stalls on Astro's dependency tree (250k+
# placements, no lockfile after hours), while `bun install` finishes in
# seconds. One workspace install up front (a docs change must not reinstall
# packages); sources copy in one layer after that. `vp run build` builds
# both apps in parallel and assembles `dist/site`. The release image always
# builds fresh in a new container, never from a task cache.
FROM docker.io/oven/bun:1.5-slim AS site
WORKDIR /site
COPY package.json bun.lock vite.config.ts ./
COPY apps/website/package.json ./apps/website/
COPY apps/dashboard/package.json ./apps/dashboard/
COPY packages/outer-stylex/package.json ./packages/outer-stylex/
# Studio manifests ride along so the frozen lockfile validates against the
# whole workspace; the install below still skips them. `--filter './'`
# keeps the root vp binary and the config's ultracite presets; without it
# `vp run build` has nothing to run on.
COPY apps/studio/package.json ./apps/studio/
COPY packages/areia/package.json ./packages/areia/
RUN bun install --frozen-lockfile --filter './' --filter outer-website --filter outer-dashboard --filter outer-stylex
COPY packages/outer-stylex ./packages/outer-stylex
COPY apps/website ./apps/website
COPY apps/dashboard ./apps/dashboard
COPY scripts/assemble-site.mjs ./scripts/
RUN ./node_modules/.bin/vp run build

# --- outer binary -------------------------------------------------------------
# Same Rust as rust-toolchain.toml (scripts/check-pins.sh refuses drift).
FROM docker.io/library/rust:1.100.0-bookworm AS build
WORKDIR /src
# mold over the default bfd link: the LTO release link is link-bound.
RUN apt-get update && apt-get install -y --no-install-recommends mold \
 && rm -rf /var/lib/apt/lists/*
ENV RUSTFLAGS="-C link-arg=-fuse-ld=mold"
# Global args reach a stage only when redeclared in it: without this the
# build would always bake `unknown` even when release.sh passes the sha.
ARG OUTER_GIT_SHA
COPY Cargo.toml Cargo.lock ./
# The whole crates/ tree: sources pull files in with include_str!/sqlx
# migrate! (apps/website/docs, migrations), and listing subdirectories here
# broke the image twice when a new one appeared. The website docs ride along
# too: the MCP `docs` tool and `outer docs tools` embed them with
# include_str!.
COPY crates ./crates
COPY apps/website/docs ./apps/website/docs
RUN --mount=type=cache,id=outer-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=outer-cargo-git,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=outer-target,target=/src/target,sharing=locked \
    cargo build --release --locked \
  && install -D -m 0755 target/release/outer /out/outer \
  && strip /out/outer

# --- runtime ------------------------------------------------------------------
# Outer itself plus git, the one binary it still spawns (platform git
# mirrors, templates and archive export). No bun, oxfmt, cello, esbuild
# or nftables: formatting, fleets, builds and egress enforcement are not
# Outer's — fleets/builds/egress are Noite's on the same host
# (deploy/noite.compose.yaml).
FROM docker.io/library/debian:bookworm-slim AS outer
RUN apt-get update && apt-get install -y --no-install-recommends \
      tini ca-certificates curl git \
  && rm -rf /var/lib/apt/lists/* \
  && mkdir -p /data
COPY --from=build /out/outer /usr/local/bin/outer
# The built web site, served on the platform host from OUTER_SITE_DIR.
COPY --from=site /site/dist/site /usr/share/outer/site
# Apache-2.0 §4(a) and §4(d): the image carries the License and the NOTICE.
COPY LICENSE NOTICE /licenses/
WORKDIR /data
ENV OUTER_DATA=/data \
    OUTER_LISTEN=127.0.0.1:8443 \
    OUTER_SITE_DIR=/usr/share/outer/site \
    MALLOC_ARENA_MAX=2
VOLUME /data
EXPOSE 8443
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/outer"]
CMD ["serve"]
