---
title: Style with coatx and StyleX
description: Use coatx recipes on ui-sdk parts for surfaces, StyleX for layout, and 360px-first responsive rules.
---

## Use coatx recipes first

Reach for coatx recipes before hand-rolled styles:

| Need | Recipe |
| --- | --- |
| Bar, card | `card`, `cardHeader`, `cardTitle`, `cardDescription`, `cardContent` |
| Actions, inputs | `button`, `input`, `inputGroup` |
| Groups, lists | `buttonGroup`, `item`, `itemGroup` |
| Feedback | `badge`, `alert`, `fieldError` |
| Overlays, navigation | `dialog`, `menu`, `popover`, `tabs` |

1. Behavior comes from `@ilha/ui-sdk` parts: one recipe class per part, static strings so server HTML and hydration match. `class={(state) => ...}` callbacks only for state-driven variants.
2. Use StyleX (`stylex.create` blocks next to the markup) only for layout (`flex`, `gap-*`, `max-w-*`) — never for what a recipe covers.
3. Colors come from `coatx/tokens.stylex` (`colors.foreground`, `colors.mutedForeground`), never hardcoded hex. Mark faint text with `cardDescription()` or the muted token, never gray utilities.
4. Ship `light` and `dark` modes only: coatx `theme(mode)` classes on `<html>` (see the template's `_theme.ts`); brand tokens through `brandThemeStyle()`. Switching needs no code.
5. Keep the stylesheet order the template sets in `layout.tsx`: `ui-sdk-layer.css` first — it declares `@layer ui-sdk, coatx;` before everything, then nests the ui-sdk base under `layer(ui-sdk)` — then `coatx-layer.css`, which nests all of `coatx/styles.css` under `layer(coatx)`, then `app.css` (document defaults). The app's own top-level StyleX `priority*` layers emit last and always beat coatx on the same element. Never reorder: StyleX names layers by priority index per compile, so only this explicit nesting keeps the app above coatx.

## Lay out phones first

1. Keep `charset` and `viewport` meta tags first in `head`.
2. Verify every page at 360px wide before desktop widths.
3. Stack by default; spread out from `40rem`/`64rem` up.
4. Use widths that fit the screen; never set fixed widths wider than 360px.
5. Shorten long text with `truncate` or `break-words`.
6. Wrap wide tables in `overflow-x-auto`.
7. Use standard button sizes for primary actions and full-width inputs.
8. Prefer `100dvh` over `100vh` so mobile browser bars never cut content.
9. Keep fixed bottom UI (bottom nav, FABs, toasts, cookie bars) clear of the Free badge: offset with `bottom: calc(env(safe-area-inset-bottom) + var(--outer-badge-space, 0px))`. The proxy appends the badge (`#outer-badge`) to Free apps; Pro pages unset the variable so it falls back to 0. Never hide, cover, or restyle the badge.

For the person-side walkthrough, see [Start from phones](/design/phones-first).
