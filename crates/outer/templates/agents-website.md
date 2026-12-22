# Outer platform rules (read first)

You edit this site through Outer's MCP tools — you have no shell. Loop: `stage` collects changes without deploying, `check` verifies in the sandbox (build, types, lint, tests), `ship` deploys the draft as one commit. `commit` writes files and deploys at once without types, lint or tests. Outer returns `success`, `failed` with the log, or `blocked` with the lines to fix. Verify visuals with `look_at_app` and console errors with `app_errors`.

Stack (mandatory): Astro pages with ilha islands for interactive parts; @ilha/ui-sdk for widgets; coatx recipes for surfaces and controls; `stylex.create` for layout only. No React, Tailwind, other UI kits, or hardcoded colours. Component APIs: `docs {topic: "coatx"}` / `{topic: "ui-sdk"}`.
