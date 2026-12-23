# Console state machines

Owners and gaps for the implicit machines in `pages/console`. One line
each: states, writer, known gap.

## Shell loaders (stale-while-revalidate)

- Per-tab SWR cache (`pages/console/_islands/swr.ts`, LRU of 100 entries, keyed by
  request URL): successes write through, so revisits render instantly.
- `loadViewData` primes its panels from the cache on loud loads (no
  skeleton) and revalidates underneath as a quiet fetch; only a true miss
  shows the skeleton. `force` skips the cache for post-write reloads
  (secrets, rollback), refreshing the cache with the fresh response.
- `enter` primes the detail panel and the target view's panels before the
  detail fetch, so switching apps never flashes skeletons for visited
  apps. `loadAccountView` primes the account/admin panels the same way
  (epoch guard retained); invite-code writes reload forced.
- `FetchState` per resource (`idle|loading|ready|stale|failed`): `loadViewData`
  writes via `startFetch`/`settleFetch` in `pages/console/_islands/state.ts`; quiet failures
  keep the last value as `stale`, bannered above `.main-body`.
- `DataKey` (`slug|view|range|epoch`) gate: every `put` lands only on key
  match; late/cross-view/cross-range responses are dropped before they can
  repaint the panel or the cache.
- Errors poll runs only on `errors`/`overview` (badge); other views skip it.
- `loadMoreActions` page: dropped unless the full key still matches.
- Inline logs refresh: same key check before writing `logs`; manual refresh
  and domain writes refresh the cache with the fresh response.
- Mutations refresh the cache, never read stale through it: domain and
  collaborator writes go through the fresh response; secrets writes reload
  forced; deletes drop the app's cache prefix; sign-out clears it.
- Gaps: admin panels still use bare `epoch` checks for landing, not keys.
- Admin Users and Apps destinations (`loading|loadingMore|error`, `pending`
  action slot in `views/admin-users.tsx`, filter drafts in
  `views/admin-apps.tsx`): their own ADMIN_VIEWS entries; each card
  fetches its own pages, `Load more` appends. Each card also keeps a
  first-page SWR cache keyed by query URL (remounts reprime +
  revalidate), a generation counter drops superseded filter pages, and
  directory writes invalidate the list prefix.

## Later machines

- Actions pagination (`loadingMore|moreError`): `loadMoreActions` appends,
  and the quiet poll merges via `mergeActionsPoll` (`pages/console/_islands/api.ts`):
  fresh rows prepend deduped by id, appended older rows stay, the older
  cursor wins while kept rows exist. Gap: none known.
- Logs follow (`LogLine[]` + follow flag in `views/logs.tsx`, keyed by
  `followGen` generation + `followSlug`): superseded streams and app
  switches stop instead of feeding the view. Gap: none known.
- Errors adoption/jump (`pendingJump` in shell, `views/errors.tsx`); gap: jump
  consumed on mount only.
- WebMCP confirm slot (`pendingConfirm` + `createConfirmHandler`); gap: one
  slot, concurrent calls overwrite.
- Deploy ops (expand rows in `ui.expanded`, `onPickSha`, retry): failed /
  cancelled / stalled rows offer Retry (confirm dialog), which calls
  `POST /api/console/apps/:slug/retry` — the shared `retry_deploy` Noite
  path (fresh idempotency key, same gates as every redeploy) — then
  refreshes the detail. Gap: none known.
- D1 grid/editor (`views/d1.tsx` local state); gap: no shell keying.
- URL route + overlays (`route` atom, `mergeRoute`/`readRoute`, drawer,
  palette, create/account modals, and the `?upgrade=1` flag that opens the
  Pro modal on Usage & plan); gap: the other overlays live outside the route.

## Popovers and menus (shared dismiss contract)

- One open at a time: shell rail menus share `Ui.openMenu`
  (`create`|`account`|null, toggled via `togglePopover` in
  `pages/console/_islands/popover.ts`); D1 filter/sort are native `<details
  data-popover>` and close each other in `onPopoverToggle`. A
  `outer:popover-opened` event bridges the two kinds both ways (shell
  open closes details; details open closes the shell menu).
- Outside pointer down, Escape (focus returns to the trigger), item
  select, and route change (`navigate` + `popstate`) close every popover.
- The WebMCP confirm dialog closes on Escape/backdrop and takes focus on
  open — its tool names and confirm behaviour are unchanged.
- Viewport: the rail-foot account menu opens upward on desktop
  (`pages/app.css`, `width >= 768px`); on mobile both rail menus are
  `position: fixed` sheets below the top bar pinned to 8px gutters (the
  mid-bar create trigger ran off the left edge with the old
  `right: 0`-only rule); rail menus cap height and scroll on short
  screens; D1 filter/sort pin to the viewport edges under 768px. No new
  dependency: daisyUI dropdown classes + CSS + native `<details>`, with
  the pure placement math (`placePopover`) and `ariaState` unit-tested
  in `pages/console/_islands/popover.test.ts`.
- ARIA states: Ilha renders boolean props as `""`/removed, so every
  boolean `aria-expanded`/`aria-pressed`/`aria-selected` in the islands
  goes through `ariaState()` → literal `"true"`/`"false"` (shell menus,
  range join, palette options, code tabs, deploy and error toggles,
  secrets eye buttons, R2 view switch; D1 toolbar summaries sync the
  same strings in `syncPopoverSummary`).

## Information architecture (user + agent friendly)

- Admin destinations live in one list: `ADMIN_VIEWS` in
  `pages/console/_islands/admin-views.ts` (Admin, Users, Apps; StyleX-free so the
  palette can import it under `vp test`), rendered as the admin
  branch section nav (`AdminSectionNav`) and the command palette entries.
  The rail account menu shows only the single "Admin" entry; Users and
  Apps stay reachable via the section tabs and the palette.
- The rail account menu deep-links Connections & keys and Usage & plan
  (one click from anywhere), not just the Account hub tab.
- Mobile tab rows (app views, account tabs) are `<nav>` with
  `aria-current`, not fake tablists; Errors status/source filters are a
  ui-sdk SegmentedControl (radiogroup + arrow keys + core-managed
  `aria-checked`, they filter one list, they are not tabs); deploy rows
  keep one toggle button each with `aria-expanded`, and the header
  Roll-back button is no longer nested inside it.
- Audited, unchanged on purpose: one `<h1>` per view (shell `main-title`;
  views render `h2` card titles / `h3` subheads only), sidebar group
  order (App, Data), overview card order (deploy → actions → errors →
  stats), per-panel loading skeletons / empty states / `role="alert"`
  errors, labelled controls and descriptive button text throughout; no
  WebMCP tool renamed.
