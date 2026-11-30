// Admin area entries: THE one place where admin destinations are listed.
// The account menu and the admin section nav below both render from here,
// so the parallel Users view (or any later admin page) lands in both by
// adding one entry — no shell restructuring, no views.tsx rewrite.
import { hrefFor, linkTo, type Route } from "./common.tsx";

/** Admin destinations, in display order. `id` must be a valid ViewId. */
export const ADMIN_VIEWS = [{ id: "admin", label: "Admin" }, { id: "admin-users", label: "Users" }] as const;

export type AdminEntryId = (typeof ADMIN_VIEWS)[number]["id"];

/**
 * Section nav for the admin branch. Renders nothing while there is a
 * single admin destination (today), so the current look stays; the
 * second entry turns it into a real tab row automatically.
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
    <nav class="tabs tabs-box tabs-sm mb-3 min-w-0" aria-label="Admin sections">
      {ADMIN_VIEWS.map((entry) => (
        <a
          key={entry.id}
          href={hrefFor(route, { view: entry.id })}
          aria-current={route.view === entry.id ? "page" : undefined}
          class={`tab shrink-0${route.view === entry.id ? " tab-active" : ""}`}
          onclick={(e: Event) => linkTo(e, () => onNavigate({ view: entry.id }))}
        >
          {entry.label}
        </a>
      ))}
    </nav>
  );
}
