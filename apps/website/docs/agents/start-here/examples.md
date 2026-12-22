---
title: Examples
description: Apply proven features with add_example, then customise.
---

New apps are empty branded shells: layout, brand, settings, and nothing to
delete. Real features live in the examples, served over MCP from the pinned
templates repo. One tool call applies one into your app as a committed,
deployed change — you only customise copy and design afterwards.

## Apply one

Call `add_example {app, name}`. It resolves the example's `requires` first,
copies every file to the same path, adds nav entries to `pages/_nav.ts`,
inserts `d1`/`r2` bindings into `void.config.ts`, renumbers migrations past
the app's highest, and commits all of it in one change through the normal
commit + gate + deploy path.
The result names the added examples, the written files, the live hrefs, and
the deploy.

Or start with features: `create_app {slug, examples: ["passkeys", "photos"]}`
seeds the template and applies the examples before the first commit, so the
app is born with working pages and one deploy.

After applying, customise copy and design with `commit`, and verify with
`look_at_app`.

## List them

Call `examples` with no arguments. Filter with `template: "app"` or
`template: "website"`. Each row names the pattern, its template, and its
files with line counts. The result ends with its own `next` step.

## Inspect one

Call `examples {name}`. The result is the pattern's README first, then its
file list with line counts — small enough to stay under 6 KB. Pass
`files: true` for the full contents in the text block (cut at the 200 KB
output budget exactly like `read_files`; `structuredContent` carries
metadata plus the file list, never the contents twice).

An unknown name refuses with `invalid_argument` and lists the valid names.
A misspelled template (`"Website"`, `"static"`) refuses the same way: only
`"app"` and `"website"` exist.

Apps created before the VICE stack refuse every example: their
`package.json` does not list the mandatory ilha + @ilha/ui-sdk + coatx
dependencies (and they carry the old `outer:` markers), so even a file-only
example would break their pre-stack build. Copy the example's files by hand
instead.

## Minimum versions

Examples ship files only: `add_example` never touches `package.json`, and
deploys install with the committed `bun.lock`. So an example whose code
uses a newer library API than the app has locked declares minimum
versions in its `example.json` (`"packages": { "coatx": ">=0.1.0-beta.3" }`),
checked against the resolved version in `bun.lock` (or the `package.json`
range's lower bound when there is no lockfile) before anything is written.
The refusal names the package, the required and installed versions, and
the fix: bump the dependency in `package.json` with `commit` (or `stage` and
`ship`) — the deploy reinstalls and commits the refreshed `bun.lock` back
to the repo (or run `check` first: it refreshes a stale lockfile in the sandbox
and reports `lockfile_refreshed: true`). Never hand-write `bun.lock`.

## Without add_example

Prefer `add_example`. If you must hand-copy (the app's files diverged and
the engine refused), the README's "What add_example does" section is the
checklist: copy each file to the same path, add the page to `pages/_nav.ts`
at the `// vice:nav-items` marker (icons into `// vice:nav-icons`), add
any dependency to `package.json` or binding to `void.config.ts` at the
`// vice:bindings` marker, and renumber migrations past the app's highest.
Finish with the README's gotchas, then verify with `look_at_app`.

Never hand-write `bun.lock`: adding the dependency to `package.json` is
enough. `check` refreshes a stale lockfile in the sandbox and reports
`lockfile_refreshed: true`; shipping then deploys it and the platform
commits the refreshed lockfile back to the repo. `bun.lock` reads through
`read_files` (it stays out of `search_code` unless
`include_generated: true`).
