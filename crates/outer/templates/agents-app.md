# Outer platform rules (read first)

You edit this app through Outer's MCP tools — you have no shell. Put file
contents in `commit` (ships at once) or `stage` them, then run `check`
(install, typecheck, lint, and tests in Outer's sandbox), then `ship`.
Outer applies `db/migrations/*.sql` on deploy and returns `success` with
the URL, `failed` with the log, or `blocked` with the lines to fix. After
touching server code, read `app_logs`; verify visuals with `look_at_app`
and console errors with `app_errors`.

Styling is coatx recipes plus small `stylex.create` layout blocks — never
Tailwind or daisyUI. Surfaces are recipes (`button()`, `card()`, … from
`coatx/*`), behavior is `@ilha/ui-sdk` parts with one recipe class per
part, and colors come from `coatx/tokens.stylex` — never hardcoded hex.
Dark mode is `theme("dark")` on `<html>`; the brand accent overrides
`primary`/`ring` through `brandThemeStyle()`.
