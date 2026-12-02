// Admin All Apps view: the directory of every app on Outer. Its own
// destination in ADMIN_VIEWS (`?t=admin-apps`, next to Admin and Users);
// it fetches its own data so the shell's account loaders stay untouched.
//
// Reads go through GET /api/console/admin/apps (404 for non-admins). Opening
// a row navigates to the normal Console app views, where the server grants
// the admin owner-equivalent access after a fresh sign-in (step-up): a 401
// here sends the admin through the sign-in flow, exactly like a session
// expiry.
import { atom } from "ilha";

import { api, apiPost, when } from "../api.ts";
import { swr } from "../swr.ts";
import { adminAppsQuery, appRowActions, type AdminAppsParams } from "./admin-apps-query.ts";

export interface AdminAppDeploy {
  id: string;
  sha: string;
  status: string;
  created_at: number;
}

export interface AdminAppRow {
  slug: string;
  name: string | null;
  owner_email: string;
  plan: string;
  visibility: string;
  moderation_state: string;
  created_at: number;
  last_deploy: AdminAppDeploy | null;
}

export interface AdminAppsPage {
  apps: AdminAppRow[];
  next: string | null;
}

export function AdminAllAppsCard({ onOpenApp }: { onOpenApp: (slug: string) => void }) {
  const draft = atom("");
  const applied = atom({ q: "", state: "", plan: "" });
  // The card remounts on every visit, so the first paint primes from the
  // SWR cache (no skeleton on revisits) and revalidates underneath.
  // First pages only: appended pages stay out of the cache, so a revisit
  // revalidates the same first page it primed. This directory is
  // read-only; the shell drops these keys on sign-out.
  const bootKey = `/api/console/admin/apps${adminAppsQuery({ q: "", state: "", plan: "", limit: 50 })}`;
  const boot = swr.get<AdminAppsPage>(bootKey);
  const rows = atom<AdminAppRow[]>(boot?.apps ?? []);
  const next = atom<string | null>(boot?.next ?? null);
  const loading = atom(boot === null);
  const booted = atom(false);
  // A generation per load: a slow page from superseded filters is dropped
  // instead of appending to the new list.
  const gen = atom(0);
  const loadingMore = atom(false);
  const error = atom<string | null>(null);
  const notice = atom<string | null>(null);
  const actionError = atom<string | null>(null);
  const pending = atom<{ kind: "suspend" | "delete"; slug: string } | null>(null);
  const restoring = atom<string | null>(null);
  const reason = atom("");
  const confirm = atom("");
  const busy = atom(false);
  const modalError = atom<string | null>(null);

  async function load(params: AdminAppsParams, append: boolean): Promise<void> {
    const url = `/api/console/admin/apps${adminAppsQuery({ ...params, limit: 50 })}`;
    const my = gen() + 1;
    gen.set(my);
    if (append) {
      loadingMore.set(true);
    } else {
      const hit = swr.get<AdminAppsPage>(url);
      if (hit !== null) {
        rows.set(hit.apps);
        next.set(hit.next);
      } else {
        loading.set(true);
      }
    }
    error.set(null);
    try {
      const page = await api<AdminAppsPage>(url);
      if (gen() !== my) {
        return;
      }
      if (append) {
        rows.set([...rows(), ...page.apps]);
      } else {
        rows.set(page.apps);
        swr.set(url, page);
      }
      next.set(page.next);
    } catch (err) {
      if (gen() !== my) {
        return;
      }
      error.set(err instanceof Error ? err.message : "could not load the apps");
    } finally {
      if (gen() === my) {
        loading.set(false);
        loadingMore.set(false);
      }
    }
  }

  function search(): void {
    const params = { q: draft().trim(), state: applied().state, plan: applied().plan };
    applied.set(params);
    void load(params, false);
  }

  async function reload(): Promise<void> {
    // The write changed the directory: drop every cached filter page so
    // the reload (and later revisits) list fresh data.
    swr.invalidatePrefix("/api/console/admin/apps");
    await load({ q: applied().q, state: applied().state, plan: applied().plan }, false);
  }

  function openAction(action: { kind: "suspend" | "delete"; slug: string }): void {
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
    if (action.kind === "delete" && confirm().trim() !== action.slug) {
      modalError.set("Type the app slug exactly to confirm.");
      return;
    }
    busy.set(true);
    modalError.set(null);
    try {
      if (action.kind === "suspend") {
        await apiPost<{ suspended: boolean }>(
          `/api/console/admin/apps/${encodeURIComponent(action.slug)}/suspend`,
          { reason: text },
        );
        notice.set(`Suspended ${action.slug}: its fleet is stopped and the wake sweep skips it.`);
      } else {
        await apiPost<{ deleted: boolean }>(
          `/api/console/admin/apps/${encodeURIComponent(action.slug)}/delete`,
          { confirm: confirm().trim(), reason: text },
        );
        notice.set(`Deleted ${action.slug} and its data. The name is free to claim again.`);
      }
      pending.set(null);
      actionError.set(null);
      await reload();
    } catch (err) {
      modalError.set(err instanceof Error ? err.message : "the action failed");
    } finally {
      busy.set(false);
    }
  }

  async function restoreApp(slug: string): Promise<void> {
    if (restoring() !== null || busy()) return;
    restoring.set(slug);
    actionError.set(null);
    try {
      await apiPost<{ restored: boolean }>(
        `/api/console/admin/apps/${encodeURIComponent(slug)}/restore`,
        {},
      );
      notice.set(`Restored ${slug}: the wake sweep picks it up again on demand.`);
      await reload();
    } catch (err) {
      actionError.set(err instanceof Error ? err.message : "the restore failed");
    } finally {
      restoring.set(null);
    }
  }

  // First paint (and every remount): revalidate the current filters. A
  // cached first page already primed the rows above, so this stays quiet
  // on revisits and shows the skeleton only on a true miss.
  if (!booted()) {
    booted.set(true);
    void load({ q: "", state: "", plan: "" }, false);
  }

  return (
    <section class="card card-border bg-base-100 min-w-0">
      <div class="card-body min-w-0">
        <h2 class="card-title m-0 min-w-0 text-base">All apps</h2>
        <p class="text-sm opacity-70 min-w-0">
          Every app on Outer. Opening one signs you in as its admin: reads and
          writes are audited, and acting on an app needs a fresh sign-in
          (15&nbsp;min) — if the Console sends you through sign-in, come back
          and retry.
        </p>
        <div class="flex min-w-0 flex-wrap items-end gap-2">
          <label class="form-control min-w-0 flex-1">
            <span class="label">
              <span class="label-text">Search slug or owner</span>
            </span>
            <input
              type="search"
              class="input input-bordered min-w-0"
              placeholder="groceries or ana@example.com"
              value={draft()}
              oninput={(e) => draft.set((e.target as HTMLInputElement).value)}
              onkeydown={(e) => {
                if ((e as KeyboardEvent).key === "Enter") search();
              }}
            />
          </label>
          <label class="form-control w-32">
            <span class="label">
              <span class="label-text">State</span>
            </span>
            <select
              class="select select-bordered"
              value={applied().state}
              onchange={(e) => {
                const state = (e.target as HTMLSelectElement).value;
                const params = { q: applied().q, state, plan: applied().plan };
                applied.set(params);
                void load(params, false);
              }}
            >
              <option value="">All states</option>
              <option value="ok">ok</option>
              <option value="held">held</option>
              <option value="suspended">suspended</option>
            </select>
          </label>
          <label class="form-control w-32">
            <span class="label">
              <span class="label-text">Plan</span>
            </span>
            <select
              class="select select-bordered"
              value={applied().plan}
              onchange={(e) => {
                const plan = (e.target as HTMLSelectElement).value;
                const params = { q: applied().q, state: applied().state, plan };
                applied.set(params);
                void load(params, false);
              }}
            >
              <option value="">All plans</option>
              <option value="free">free</option>
              <option value="pro">pro</option>
            </select>
          </label>
          <button class="btn btn-sm btn-neutral" onclick={search}>
            Search
          </button>
          <button
            class="btn btn-sm"
            onclick={() => {
              draft.set("");
              const params = { q: "", state: "", plan: "" };
              applied.set(params);
              void load(params, false);
            }}
          >
            Reset
          </button>
        </div>
        {notice() !== null ? (
          <div class="alert alert-success alert-soft min-w-0" role="status">
            <span class="min-w-0">{notice()}</span>
          </div>
        ) : null}
        {actionError() !== null ? (
          <div class="alert alert-error alert-soft min-w-0" role="alert">
            <span class="min-w-0">{actionError()}</span>
          </div>
        ) : null}
        {loading() ? (
          <div class="skeleton h-24 w-full" role="status" aria-label="Loading apps" />
        ) : error() !== null ? (
          <div class="alert alert-error alert-soft min-w-0" role="alert">
            <span class="min-w-0">{error()}</span>
            <button class="btn btn-sm" onclick={search}>
              Retry
            </button>
          </div>
        ) : rows().length === 0 ? (
          <div class="py-6 text-center text-sm opacity-70">No apps match.</div>
        ) : (
          <div class="overflow-x-auto min-w-0">
            <table class="table table-fixed w-full">
              <colgroup>
                <col style="width: 22%" />
                <col style="width: 20%" />
                <col style="width: 8%" />
                <col style="width: 10%" />
                <col style="width: 12%" />
                <col style="width: 12%" />
                <col style="width: 16%" />
              </colgroup>
              <thead>
                <tr>
                  <th>App</th>
                  <th>Owner</th>
                  <th>Plan</th>
                  <th>State</th>
                  <th>Last deploy</th>
                  <th>Created</th>
                  <th>Actions</th>
                </tr>
              </thead>
              <tbody>
                {rows().map((row) => (
                  <tr>
                    <td class="min-w-0">
                      <button
                        class="link link-hover truncate font-mono"
                        title={row.slug}
                        onclick={() => onOpenApp(row.slug)}
                      >
                        {row.slug}
                      </button>
                      {row.name !== null && row.name !== "" ? (
                        <div class="truncate text-xs opacity-70" title={row.name}>
                          {row.name}
                        </div>
                      ) : null}
                    </td>
                    <td class="truncate min-w-0" title={row.owner_email}>
                      {row.owner_email}
                    </td>
                    <td>
                      <span class={row.plan === "pro" ? "badge badge-soft badge-info" : "badge badge-soft badge-ghost"}>{row.plan}</span>
                    </td>
                    <td>
                      <span class={row.moderation_state === "suspended" ? "badge badge-soft badge-error" : row.moderation_state === "held" ? "badge badge-soft badge-warning" : "badge badge-soft badge-ghost"}>{row.moderation_state}</span>
                    </td>
                    <td class="truncate min-w-0" title={row.last_deploy?.sha ?? "never deployed"}>
                      {row.last_deploy === null ? (
                        <span class="opacity-60">never</span>
                      ) : (
                        `${row.last_deploy.status} · ${row.last_deploy.sha.slice(0, 8)}`
                      )}
                    </td>
                    <td class="min-w-0">{when(row.created_at)}</td>
                    <td class="min-w-0">
                      <div class="flex min-w-0 flex-wrap gap-1">
                        {appRowActions(row.moderation_state).includes("suspend") ? (
                          <button
                            class="btn btn-xs btn-warning btn-soft"
                            onclick={() => openAction({ kind: "suspend", slug: row.slug })}
                          >
                            Suspend
                          </button>
                        ) : (
                          <button
                            class="btn btn-xs"
                            disabled={restoring() === row.slug}
                            onclick={() => void restoreApp(row.slug)}
                          >
                            {restoring() === row.slug ? "Restoring…" : "Restore"}
                          </button>
                        )}
                        <button
                          class="btn btn-xs btn-error btn-soft"
                          onclick={() => openAction({ kind: "delete", slug: row.slug })}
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
              onclick={() =>
                void load(
                  {
                    q: applied().q,
                    state: applied().state,
                    plan: applied().plan,
                    before: next(),
                  },
                  true,
                )
              }
            >
              {loadingMore() ? "Loading…" : "Load more"}
            </button>
          </div>
        ) : null}
      </div>
      {pending() !== null ? (
        <div class="modal modal-open" role="dialog" aria-modal="true" aria-label={`Confirm ${pending()!.kind} ${pending()!.slug}`}>
          <div class="modal-box min-w-0">
            <h3 class="mb-2 min-w-0 truncate text-base font-semibold" title={`${pending()!.kind} ${pending()!.slug}`}>
              {pending()!.kind === "suspend" ? `Suspend ${pending()!.slug}?` : `Delete ${pending()!.slug}?`}
            </h3>
            <p class="m-0 min-w-0 break-words text-sm opacity-70">
              {pending()!.kind === "suspend"
                ? "Stops its fleet and purges its cached pages. The wake sweep skips suspended apps until restored. Audited with your reason."
                : "Deletes the app, its code, data and files. The name is free to claim again immediately. This cannot be undone. Audited with your reason."}
            </p>
            <label class="form-control mt-3 min-w-0">
              <span class="label">
                <span class="label-text">Reason (audited)</span>
              </span>
              <input
                type="text"
                class="input input-bordered min-w-0"
                placeholder="spam, phishing, …"
                value={reason()}
                oninput={(e) => reason.set((e.target as HTMLInputElement).value)}
              />
            </label>
            {pending()!.kind === "delete" ? (
              <label class="form-control mt-2 min-w-0">
                <span class="label">
                  <span class="label-text">Type the app slug to confirm</span>
                </span>
                <input
                  type="text"
                  class="input input-bordered min-w-0 font-mono"
                  placeholder={pending()!.slug}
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
                class={pending()!.kind === "delete" ? "btn btn-sm btn-error" : "btn btn-sm btn-warning"}
                disabled={busy()}
                onclick={() => void runPending()}
              >
                {busy()
                  ? "Working…"
                  : pending()!.kind === "suspend"
                    ? "Suspend app"
                    : "Delete app"}
              </button>
            </div>
          </div>
        </div>
      ) : null}
    </section>
  );
}
