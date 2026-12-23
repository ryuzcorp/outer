// Admin area entries: THE one place where admin destinations are listed.
// The section nav and the command palette render from here; the account
// menu shows only the single "Admin" entry (the other destinations stay
// reachable via the admin section tabs and the palette).
//
// StyleX-free on purpose: palette.tsx imports this and `vp test` cannot
// evaluate `stylex.create`/`defineVars` without the babel plugin.
/** Admin destinations, in display order. `id` must be a valid ViewId. */

export const ADMIN_VIEWS = [
  { id: "admin", label: "Admin" },
  { id: "admin-users", label: "Users" },
  { id: "admin-apps", label: "Apps" },
] as const;
export type AdminEntryId = (typeof ADMIN_VIEWS)[number]["id"];
