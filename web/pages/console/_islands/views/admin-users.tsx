// Admin Users view: the directory of every account on Outer. Its own
// ADMIN_VIEWS destination next to Admin; it fetches its own data so the
// shell's account loaders stay untouched.
//
// Reads go through GET /api/console/admin/users (404 for non-admins).
// Ban reuses POST /api/console/admin/accounts/ban; unban and delete go
// through POST /api/console/admin/users/unban and
// POST /api/console/admin/users/delete. All three writes need a fresh
// admin sign-in (15 min): a 401 here sends the admin through the sign-in
// flow, exactly like a session expiry.
import { atom } from "ilha";

import { api, apiPost, when } from "../api.ts";
import { swr } from "../swr.ts";
import { adminUsersQuery, type AdminUsersParams } from "./admin-users-query.ts";

export interface AdminUserRow {
  email: string;
  created_at: number;
  last_active_at: number;
  last_sign_in_at: number | null;
  plan: string;
  plan_status: string | null;
  has_customer: boolean;
  has_subscription: boolean;
  apps_count: number;
  banned: boolean;
  signup_source: string | null;
  signup_via: string | null;
}

export interface AdminUsersPage {
  users: AdminUserRow[];
  next: string | null;
  source_counts: Record<string, number>;
}

type SortKey = "created:desc" | "created:asc" | "active:desc" | "active:asc";

interface PendingAction {
    kind: "ban" | "unban" | "delete";
    email: string;
}

function sortParams(sort: SortKey): { sort: string; order: string } {
  const [s, order] = sort.split(":");
  return { sort: s, order };
}

/// Compact first-touch attribution for one row: `source / via`, either half,
/// or "—" when Outer never recorded one.
function sourceLabel(row: AdminUserRow): string {
  if (row.signup_source !== null && row.signup_via !== null) {
    return `${row.signup_source} / ${row.signup_via}`;
  }
  return row.signup_source ?? row.signup_via ?? "—";
}

function sourceTitle(row: AdminUserRow): string {
  const label = sourceLabel(row);
  return label === "—" ? "no signup source recorded" : `signed up via ${label}`;
}

export function AdminUsersCard() {
  const draft = atom("");
  const applied = atom({ q: "", plan: "", status: "", created: "", sort: "created:desc" as SortKey });
  // The card remounts on every visit, so the first paint primes from the
  // SWR cache (no skeleton on revisits) and revalidates underneath.
  // First pages only: appended pages stay out of the cache, so a revisit
  // revalidates the same first page it primed.
  const bootParams = { q: "", plan: "", status: "", created: "", ...sortParams("created:desc" as SortKey) };
  const bootKey = `/api/console/admin/users${adminUsersQuery({ ...bootParams, limit: 50 })}`;
  const boot = swr.get<AdminUsersPage>(bootKey);
  const rows = atom<AdminUserRow[]>(boot?.users ?? []);
  const next = atom<string | null>(boot?.next ?? null);
  const sourceCounts = atom<Record<string, number>>(boot?.source_counts ?? {});
  const loading = atom(boot === null);
  const booted = atom(false);
  // A generation per load: a slow page from superseded filters is dropped
  // instead of appending to the new list.
  const gen = atom(0);
  const loadingMore = atom(false);
  const error = atom<string | null>(null);
  const notice = atom<string | null>(null);
  const pending = atom<PendingAction | null>(null);
  const reason = atom("");
  const confirm = atom("");
  const busy = atom(false);
  const modalError = atom<string | null>(null);

  async function load(params: AdminUsersParams, append: boolean): Promise<void> {
    const url = `/api/console/admin/users${adminUsersQuery({ ...params, limit: 50 })}`;
    const my = gen() + 1;
    gen.set(my);
    if (append) {
      loadingMore.set(true);
    } else {
      const hit = swr.get<AdminUsersPage>(url);
      if (hit !== null) {
        rows.set(hit.users);
        next.set(hit.next);
        if (hit.source_counts !== undefined) sourceCounts.set(hit.source_counts);
      } else {
        loading.set(true);
      }
    }
    error.set(null);
    try {
      const page = await api<AdminUsersPage>(url);
      if (gen() !== my) {
        return;
      }
      if (append) {
        rows.set([...rows(), ...page.users]);
      } else {
        rows.set(page.users);
        swr.set(url, page);
        if (page.source_counts !== undefined) sourceCounts.set(page.source_counts);
      }
      next.set(page.next);
    } catch (err) {
      if (gen() !== my) {
        return;
      }
      error.set(err instanceof Error ? err.message : "could not load the users");
    } finally {
      if (gen() === my) {
        loading.set(false);
        loadingMore.set(false);
      }
    }
  }

  function search(): void {
    const params = { ...applied(), q: draft().trim() };
    applied.set(params);
    void load({ ...params, ...sortParams(params.sort) }, false);
  }

  function openAction(action: PendingAction): void {
    pending.set(action);
    reason.set("");
    confirm.set("");
    modalError.set(null);
  }

  async function runPending(): Promise<void> {
    const action = pending();
    if (action === null || busy()) return;
    const text = reason().trim();
    if (text === "") {
      modalError.set("A reason is required: it lands in the audit row.");
      return;
    }
    if (action.kind === "delete") {
      if (confirm().trim().toLowerCase() !== action.email.toLowerCase()) {
        modalError.set("Type the account email exactly to confirm.");
        return;
      }
    }
    busy.set(true);
    modalError.set(null);
    try {
      if (action.kind === "ban") {
        const banned = await apiPost<{ banned: boolean; billing_warning?: string | null }>(
          "/api/console/admin/accounts/ban",
          { email: action.email, reason: text },
        );
        notice.set(
          `Banned ${action.email}: sign-in refused, apps parked as stopped.` +
            (banned.billing_warning ? ` Warning: ${banned.billing_warning}` : ""),
        );
      } else if (action.kind === "unban") {
        await apiPost<{ unbanned: boolean }>("/api/console/admin/users/unban", {
          email: action.email,
          reason: text,
        });
        notice.set(`Unbanned ${action.email}: sign-in works again. Owned apps stay stopped until restored.`);
      } else {
         await apiPost<{
           deleted: boolean;
           deleted_apps?: string[];
           transferred_apps?: { slug: string; heir_email: string }[];
         }>("/api/console/admin/users/delete", {
           email: action.email,
           confirm: confirm().trim(),
           reason: text,
         }).then((out) => {
           const moved = (out.transferred_apps ?? [])
             .map((t) => `${t.slug} → ${t.heir_email}`)
             .join(", ");
           notice.set(
             `Deleted ${action.email} and its apps without collaborators.` +
               (moved === "" ? "" : ` Passed to collaborators: ${moved}.`),
           );
         });
      }
      pending.set(null);
      // The write changed the directory: drop every cached filter page so
      // the reload (and later revisits) list fresh data.
      swr.invalidatePrefix("/api/console/admin/users");
      const params = applied();
      await load({ ...params, ...sortParams(params.sort) }, false);
    } catch (err) {
      modalError.set(err instanceof Error ? err.message : "the action failed");
    } finally {
      busy.set(false);
    }
  }

  // First paint (and every remount): revalidate the current filters. A
  // cached first page already primed the rows above, so this stays quiet
  // on revisits and shows the skeleton only on a true miss.
  if (!booted()) {
    booted.set(true);
    const params = applied();
    void load({ ...params, ...sortParams(params.sort) }, false);
  }

  const action = pending();
  return (
    <section class="card card-border bg-base-100 min-w-0" aria-label="Users">
      <div class="card-body min-w-0">
        <h2 class="card-title m-0 min-w-0 text-base">Users</h2>
         <p class="text-sm opacity-70 min-w-0">
           Every account on Outer. Bans refuse sign-in and park the owner's
           apps as stopped, canceling a live subscription without refund;
           unbans restore sign-in only (apps stay stopped until restored);
           deletes remove the account and apps without collaborators — an app
           with a collaborator passes to its oldest collaborator with an active account instead.
           Every write is audited, and acting needs a fresh sign-in
           (15&nbsp;min) — if the Console sends you through sign-in, come back
           and retry.
        </p>
        {Object.keys(sourceCounts()).length > 0 ? (
          <p class="text-xs opacity-70 min-w-0">
            Sources:{" "}
            {Object.entries(sourceCounts())
              .sort((a, b) => b[1] - a[1])
              .map(([source, count], i) => (
                <span>
                  {i > 0 ? " · " : ""}
                  {source} ({count})
                </span>
              ))}
          </p>
        ) : null}
        {notice() !== null ? (
          <div class="alert alert-success alert-soft min-w-0" role="status">
            <span class="min-w-0">{notice()}</span>
          </div>
        ) : null}
        <div class="flex min-w-0 flex-wrap items-end gap-2">
          <label class="form-control min-w-0 flex-1">
            <span class="label">
              <span class="label-text">Search email</span>
            </span>
            <input
              type="search"
              class="input input-bordered min-w-0"
              placeholder="ana@example.com"
              value={draft()}
              oninput={(e) => draft.set((e.target as HTMLInputElement).value)}
              onkeydown={(e) => {
                if ((e as KeyboardEvent).key === "Enter") search();
              }}
            />
          </label>
          <label class="form-control w-28">
            <span class="label">
              <span class="label-text">Plan</span>
            </span>
            <select
              class="select select-bordered"
              value={applied().plan}
              onchange={(e) => {
                const params = { ...applied(), plan: (e.target as HTMLSelectElement).value };
                applied.set(params);
                void load({ ...params, ...sortParams(params.sort) }, false);
              }}
            >
              <option value="">All plans</option>
              <option value="free">free</option>
              <option value="pro">pro</option>
            </select>
          </label>
          <label class="form-control w-28">
            <span class="label">
              <span class="label-text">Status</span>
            </span>
            <select
              class="select select-bordered"
              value={applied().status}
              onchange={(e) => {
                const params = { ...applied(), status: (e.target as HTMLSelectElement).value };
                applied.set(params);
                void load({ ...params, ...sortParams(params.sort) }, false);
              }}
            >
              <option value="">All</option>
              <option value="active">active</option>
              <option value="banned">banned</option>
            </select>
          </label>
          <label class="form-control w-28">
            <span class="label">
              <span class="label-text">Signed up</span>
            </span>
            <select
              class="select select-bordered"
              value={applied().created}
              onchange={(e) => {
                const params = { ...applied(), created: (e.target as HTMLSelectElement).value };
                applied.set(params);
                void load({ ...params, ...sortParams(params.sort) }, false);
              }}
            >
              <option value="">Any time</option>
              <option value="7d">Last 7 days</option>
              <option value="30d">Last 30 days</option>
            </select>
          </label>
          <label class="form-control w-36">
            <span class="label">
              <span class="label-text">Sort</span>
            </span>
            <select
              class="select select-bordered"
              value={applied().sort}
              onchange={(e) => {
                const params = { ...applied(), sort: (e.target as HTMLSelectElement).value as SortKey };
                applied.set(params);
                void load({ ...params, ...sortParams(params.sort) }, false);
              }}
            >
              <option value="created:desc">Newest</option>
              <option value="created:asc">Oldest</option>
              <option value="active:desc">Recently active</option>
              <option value="active:asc">Least active</option>
            </select>
          </label>
          <button class="btn btn-sm btn-neutral" onclick={search}>
            Search
          </button>
          <button
            class="btn btn-sm"
            onclick={() => {
              draft.set("");
              const params = { q: "", plan: "", status: "", created: "", sort: "created:desc" as SortKey };
              applied.set(params);
              void load({ ...params, ...sortParams(params.sort) }, false);
            }}
          >
            Reset
          </button>
        </div>
        {loading() ? (
          <div class="skeleton h-24 w-full" role="status" aria-label="Loading users" />
        ) : error() !== null ? (
          <div class="alert alert-error alert-soft min-w-0" role="alert">
            <span class="min-w-0">{error()}</span>
            <button class="btn btn-sm" onclick={search}>
              Retry
            </button>
          </div>
        ) : rows().length === 0 ? (
          <div class="py-6 text-center text-sm opacity-70">No users match.</div>
        ) : (
          <div class="overflow-x-auto min-w-0">
            <table class="table table-fixed w-full">
              <colgroup>
                <col style="width: 22%" />
                <col style="width: 12%" />
                <col style="width: 12%" />
                <col style="width: 10%" />
                <col style="width: 6%" />
                <col style="width: 8%" />
                <col style="width: 14%" />
                <col style="width: 16%" />
              </colgroup>
              <thead>
                <tr>
                  <th>Email</th>
                  <th>Created</th>
                  <th>Last active</th>
                  <th>Plan</th>
                  <th>Apps</th>
                  <th>State</th>
                  <th>Source</th>
                  <th>
                    <span class="sr-only">Actions</span>
                  </th>
                </tr>
              </thead>
              <tbody>
                {rows().map((row) => (
                  <tr>
                    <td class="truncate min-w-0 font-mono" title={row.email}>
                      {row.email}
                    </td>
                    <td class="min-w-0">{when(row.created_at)}</td>
                    <td class="min-w-0" title={row.last_sign_in_at === null ? "never signed in" : `last sign-in ${when(row.last_sign_in_at)}`}>
                      {when(row.last_active_at)}
                    </td>
                    <td>
                      <span class={row.plan === "pro" ? "badge badge-soft badge-info" : "badge badge-soft badge-ghost"}>{row.plan}</span>
                      {row.plan_status !== null && row.plan_status !== "active" ? (
                        <div class="mt-0.5 text-xs opacity-70" title={`plan status: ${row.plan_status}`}>
                          {row.plan_status}
                        </div>
                      ) : null}
                      {row.has_subscription ? (
                        <div class="mt-0.5 text-xs opacity-70" title="holds a live Stripe subscription">
                          billed
                        </div>
                      ) : null}
                    </td>
                    <td>{row.apps_count}</td>
                    <td>
                      {row.banned ? (
                        <span class="badge badge-soft badge-error">banned</span>
                      ) : (
                        <span class="badge badge-soft badge-ghost">active</span>
                      )}
                    </td>
                    <td class="truncate min-w-0 text-xs" title={sourceTitle(row)}>
                      {sourceLabel(row)}
                    </td>
                    <td class="min-w-0">
                      <div class="flex min-w-0 flex-wrap gap-1">
                        {row.banned ? (
                          <button
                            class="btn btn-xs"
                            onclick={() =>
                              openAction({ kind: "unban", email: row.email })
                            }
                          >
                            Unban
                          </button>
                        ) : (
                          <button
                            class="btn btn-xs btn-warning"
                            onclick={() =>
                              openAction({ kind: "ban", email: row.email })
                            }
                          >
                            Ban
                          </button>
                        )}
                        <button
                          class="btn btn-xs btn-error btn-soft"
                          onclick={() =>
                            openAction({ kind: "delete", email: row.email })
                          }
                        >
                          Delete
                        </button>
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
        {next() !== null && !loading() ? (
          <div class="mt-2">
            <button
              class="btn btn-sm"
              disabled={loadingMore()}
              onclick={() => {
                const params = applied();
                void load({ ...params, ...sortParams(params.sort), before: next() }, true);
              }}
            >
              {loadingMore() ? "Loading…" : "Load more"}
            </button>
          </div>
        ) : null}
      </div>
      {action !== null ? (
        <div class="modal modal-open" role="dialog" aria-modal="true" aria-label={`Confirm ${action.kind} ${action.email}`}>
          <div class="modal-box min-w-0">
            <h3 class="mb-2 min-w-0 truncate text-base font-semibold" title={`${action.kind} ${action.email}`}>
              {action.kind === "ban" ? `Ban ${action.email}?` : action.kind === "unban" ? `Unban ${action.email}?` : `Delete ${action.email}?`}
            </h3>
             <p class="m-0 min-w-0 break-words text-sm opacity-70">
               {action.kind === "ban"
               ? "Refuses sign-in and parks every owned app as stopped. Cancels a live Stripe subscription immediately (no refund). Audited with your reason."
                 : action.kind === "unban"
                   ? "Restores sign-in. Owned apps stay stopped until you restore each one. Audited with your reason."
                  : "Removes the account, apps without collaborators, sessions and usage through the same path as self-deletion, canceling a live Stripe subscription first (no automatic refund). An app with a collaborator passes to its oldest collaborator with an active account instead of deleting. This cannot be undone. Audited with your reason."}
             </p>
            <label class="form-control mt-3 min-w-0">
              <span class="label">
                <span class="label-text">Reason (audited)</span>
              </span>
              <input
                type="text"
                class="input input-bordered min-w-0"
                placeholder="spam, chargeback, …"
                value={reason()}
                oninput={(e) => reason.set((e.target as HTMLInputElement).value)}
              />
            </label>
            {action.kind === "delete" ? (
              <label class="form-control mt-2 min-w-0">
                <span class="label">
                  <span class="label-text">Type the account email to confirm</span>
                </span>
                <input
                  type="text"
                  class="input input-bordered min-w-0 font-mono"
                  placeholder={action.email}
                  autocomplete="off"
                  value={confirm()}
                  oninput={(e) => confirm.set((e.target as HTMLInputElement).value)}
                />
              </label>
            ) : null}
            {modalError() !== null ? (
              <div class="alert alert-error alert-soft mt-3 min-w-0" role="alert">
                <span class="min-w-0 break-words text-sm">{modalError()}</span>
              </div>
            ) : null}
            <div class="modal-action">
              <button
                class="btn btn-sm"
                disabled={busy()}
                onclick={() => pending.set(null)}
              >
                Cancel
              </button>
              <button
                class={action.kind === "delete" ? "btn btn-sm btn-error" : action.kind === "ban" ? "btn btn-sm btn-warning" : "btn btn-sm btn-neutral"}
                disabled={busy()}
                onclick={() => void runPending()}
              >
                {busy()
                  ? "Working…"
                  : action.kind === "ban"
                    ? "Ban account"
                    : action.kind === "unban"
                      ? "Unban account"
                      : "Delete account"}
              </button>
            </div>
          </div>
        </div>
      ) : null}
    </section>
  );
}
