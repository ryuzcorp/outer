# Outer

<img src="apps/website/public/logo.svg" alt="Outer logo" width="72" />

**Your agent builds it. Outer runs it.**

Outer hosts the apps your AI agent builds, with a database, sign-in and email, at a link you can share.

Your agent connects to Outer over [MCP](https://modelcontextprotocol.io):
it writes the app with [Ilha](https://github.com/ilhajs/ilha) + Void and
commits it, and Outer builds and serves it at `https://<slug>.outer.now`
within seconds.

In Claude or ChatGPT, add Outer from the
[Claude directory](https://claude.ai/directory/outer) or
[ChatGPT plugins](https://chatgpt.com/plugins/plugin_asdk_app_6b07f73957d88191ae53334a3762407f).
Other agents connect at:

```
https://outer.now/mcp
```

[Connect your agent](https://outer.now/get-started/connect) ·
[Quickstart](https://outer.now/get-started/quickstart) ·
[Open Console](https://outer.now/console) · [Docs](https://outer.now)

## How it works

Connect your agent, ask for an app, refine it by chatting, and share the
live link. The full loop takes about ten minutes — start at
[Quickstart](https://outer.now/get-started/quickstart).

## Core concepts

Three terms, used everywhere:

- **App** — a web app or website your agent built, live at
  `https://<slug>.outer.now`. Unlisted by default: anyone with the link
  can visit, nobody can find it by browsing.
- **Agent** — your AI agent (Claude, Codex, ChatGPT, …), connected to
  Outer over MCP. The agent writes the code, ships it, and reads back
  the result.
- **Deploy** — one shipped change. Every change waits for its deploy
  and reports back: `success` with the URL, `failed` with the log tail,
  or `blocked` with the exact lines to fix.

## What you can build

Anything the Ilha + Void template can express, backed by D1, KV, Durable
Objects, R2, queues, cron and realtime: family tools, sign-up sheets,
dashboards, games, chat rooms, scheduled digests. Concrete starters with
copy-paste prompts:
[What you can build](https://outer.now/get-started/what-you-can-build).

## Get help

- Ask your agent first. It reads the docs over MCP (the `docs` tool)
  and relays refusal messages verbatim.
- Deploy stuck? The [FAQ](https://outer.now/help/faq) covers sign-in,
  blocked deploys, and cold starts.
- Prompting tips: [how to ask](https://outer.now/get-started/prompting)
  so your agent gets it right the first time.

## Status

Outer is in open beta. Anyone can sign up with an email address.
Details: [Sign in](https://outer.now/get-started/sign-in).

Scripts and clients without OAuth mint an API key at
[outer.now/keys](https://outer.now/keys).

[Terms](https://outer.now/terms) · [Privacy](https://outer.now/privacy)

## Development

You need Rust (stable) and `git`.

```bash
cargo test
OUTER_STORE=memory cargo run -- serve
curl http://127.0.0.1:8080/ready
```

### Workflow

Maintainers push directly to `main`; CI (`.github/workflows/ci.yml`) runs on
every push to `main` and on pull requests. Enable the fast local gates once
per checkout:

```bash
git config core.hooksPath .githooks
```

Pre-commit checks staged Rust and shell files and looks for live credentials.
It also runs migration, pin and landing checks when those paths are staged.
Pre-push runs clippy and the web build for relevant changes to `main`.
`deploy/release.sh` requires green CI for the exact commit pushed to `main`.

## License

[Apache-2.0](LICENSE). Parts of Outer are derived from [Noite](https://github.com/ryuzcorp/noite), also Apache-2.0; see [NOTICE](NOTICE).
