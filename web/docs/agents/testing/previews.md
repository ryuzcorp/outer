---
title: Trial changes with preview deploys
description: Ship preview commits, promote or discard them, and respect preview rules.
---

Trial a change before it goes live: commit with `preview: true` to deploy the same app at `https://<slug>--preview.outer.now`. Live stays untouched until promotion.

```jsonc
// Trial a change:
{ "tool": "commit", "app": "grocery", "message": "Reorder the list", "edits": […], "preview": true }
// Ship it:
{ "tool": "preview", "app": "grocery", "action": "promote" }
// Throw it away:
{ "tool": "preview", "app": "grocery", "action": "discard" }
```

## Run the preview loop

1. Commit with `preview: true` to refresh the app's one preview.
2. Expect the same pipeline as live: install, build, moderation gate, migrations from scratch, then Cello deploy.
3. Expect an empty namespace but live secrets: the preview fleet starts with fresh D1/KV/R2 state and never touches live data, yet the deploy injects the app's live secrets as env vars, so preview code can read every secret.
4. Share the preview URL for click-through; unlisted previews answer `noindex` like live.
5. Promote with `preview {app, action: "promote"}` to fast-forward main and deploy normally.
6. Discard with `preview {app, action: "discard"}` to stop the fleet and remove trial state.
7. Expect automatic discard after 24 hours without requests.
8. Pass `preview: true` to `deploy_status` (plus `log: true` for build output) when following a preview run.

## Respect the preview rules

1. Require the owner's Pro plan for preview commits and promotion; otherwise expect `payment_required`.
2. Count each preview commit as one code change; promotion moves a ref and costs nothing.
3. Compare `base` against the preview tip on preview commits, not main.
4. Keep a clean line for promotion; a later live commit blocks it with `conflict`.
5. Recover from `conflict` by running `preview` with `action: "discard"`, committing a fresh preview from the new live version, then promoting.
6. Respect host capacity `OUTER_PREVIEW_MAX` (default 20); past it expect `rate_limited` with `retry_after_s`.
7. Never name an app `*--preview`; those slugs stay reserved so live and preview URLs never collide.
8. Discard the active preview before renaming a native app; renames with an active preview refuse, and hosted apps refuse renames outright.

For the person-side walkthrough, see [Preview changes](/testing/preview-deploys).
