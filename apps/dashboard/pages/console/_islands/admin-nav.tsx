import { tabsList, tabsTab } from "coatx/tabs";

import { ADMIN_VIEWS } from "./admin-views.ts";
import { hrefFor, linkTo, type Route } from "./common.tsx";
import { ui, x } from "./ui.stylex.ts";

export type { AdminEntryId } from "./admin-views.ts";

/**
 * Section nav for the admin branch. Renders nothing while there is a
 * single admin destination, so the row appears automatically once a
 * second entry lands.
 */
export function AdminSectionNav({
  route,
  onNavigate,
}: {
  route: Route;
  onNavigate: (next: Partial<Route>) => void;
}) {
  if (ADMIN_VIEWS.length < 2) {
    return null;
  }
  return (
    <nav class={`${tabsList()} ${x(ui.wFull, ui.minW0, ui.mb3)}`} aria-label="Admin sections">
      {ADMIN_VIEWS.map((entry) => (
        <a
          key={entry.id}
          href={hrefFor(route, { view: entry.id })}
          aria-current={route.view === entry.id ? "page" : undefined}
          class={`${tabsTab({ selected: route.view === entry.id })} ${x(ui.plainLink)}`}
          onclick={(e: Event) => linkTo(e, () => onNavigate({ view: entry.id }))}
        >
          {entry.label}
        </a>
      ))}
    </nav>
  );
}
