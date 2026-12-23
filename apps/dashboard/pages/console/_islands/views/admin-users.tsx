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
import * as stylex from "@stylexjs/stylex";
import { atom } from "ilha";

import { alert } from "coatx/alert";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
import { card, cardContent, cardTitle } from "coatx/card";
import {
  dialogBackdrop,
  dialogContent,
  dialogFooter,
  dialogTitle,
  dialogDescription,
} from "coatx/dialog";
import { field } from "coatx/field";
import { input } from "coatx/input";
import { label } from "coatx/label";
import { nativeSelect } from "coatx/native-select";
import { skeleton } from "coatx/skeleton";
import {
  table,
  tableBody,
  tableCell,
  tableContainer,
  tableHead,
  tableHeader,
  tableRow,
} from "coatx/table";
import {
  Dialog,
  DialogBackdrop,
  DialogContent,
  DialogDescription,
  DialogTitle,
} from "@ilha/ui-sdk/dialog";

import { x, ui } from "../ui.stylex.ts";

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

const s = stylex.create({
  mt05: { marginTop: "0.125rem" },
  mt2: { marginTop: "0.5rem" },
  mt3: { marginTop: "0.75rem" },
  py6: { paddingBlock: "1.5rem" },
  skel: { height: "6rem" },
  w28: { width: "7rem" },
  w36: { width: "9rem" },
});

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
  const applied = atom({
    q: "",
    plan: "",
    status: "",
    created: "",
    sort: "created:desc" as SortKey,
  });
  // The card remounts on every visit, so the first paint primes from the
  // SWR cache (no skeleton on revisits) and revalidates underneath.
  // First pages only: appended pages stay out of the cache, so a revisit
  // revalidates the same first page it primed.
  const bootParams = {
    q: "",
    plan: "",
    status: "",
    created: "",
    ...sortParams("created:desc" as SortKey),
  };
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
        notice.set(
          `Unbanned ${action.email}: sign-in works again. Owned apps stay stopped until restored.`,
        );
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
    <section class={`${card()} ${x(ui.minW0)}`} aria-label="Users">
      <div class={`${cardContent()} ${x(ui.minW0, ui.flexCol, ui.gap3)}`}>
        <h2 class={`${cardTitle()} ${x(ui.m0, ui.minW0)}`}>Users</h2>
        <p class={`${x(ui.textSm, ui.opacity70, ui.minW0, ui.m0)}`}>
          Every account on Outer. Bans refuse sign-in and park the owner's apps as stopped,
          canceling a live subscription without refund; unbans restore sign-in only (apps stay
          stopped until restored); deletes remove the account and apps without collaborators — an
          app with a collaborator passes to its oldest collaborator with an active account instead.
          Every write is audited, and acting needs a fresh sign-in (15&nbsp;min) — if the Console
          sends you through sign-in, come back and retry.
        </p>
        {Object.keys(sourceCounts()).length > 0 ? (
          <p class={`${x(ui.textXs, ui.opacity70, ui.minW0, ui.m0)}`}>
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
          <div class={`${alert()} ${x(ui.minW0)}`} role="status">
            <span class={x(ui.minW0)}>{notice()}</span>
          </div>
        ) : null}
        <div class={x(ui.minW0, ui.flex, ui.flexWrap, ui.itemsEnd, ui.gap2)}>
          <label class={`${field()} ${x(ui.minW0, ui.flex1)}`}>
            <span class={label()}>Search email</span>
            <input
              type="search"
              class={`${input()} ${x(ui.minW0)}`}
              placeholder="ana@example.com"
              value={draft()}
              oninput={(e) => draft.set((e.target as HTMLInputElement).value)}
              onkeydown={(e) => {
                if ((e as KeyboardEvent).key === "Enter") search();
              }}
            />
          </label>
          <label class={`${field()} ${x(ui.minW0, s.w28)}`}>
            <span class={label()}>Plan</span>
            <select
              class={`${nativeSelect()} ${x(ui.minW0)}`}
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
          <label class={`${field()} ${x(ui.minW0, s.w28)}`}>
            <span class={label()}>Status</span>
            <select
              class={`${nativeSelect()} ${x(ui.minW0)}`}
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
          <label class={`${field()} ${x(ui.minW0, s.w28)}`}>
            <span class={label()}>Signed up</span>
            <select
              class={`${nativeSelect()} ${x(ui.minW0)}`}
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
          <label class={`${field()} ${x(ui.minW0, s.w36)}`}>
            <span class={label()}>Sort</span>
            <select
              class={`${nativeSelect()} ${x(ui.minW0)}`}
              value={applied().sort}
              onchange={(e) => {
                const params = {
                  ...applied(),
                  sort: (e.target as HTMLSelectElement).value as SortKey,
                };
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
          <button type="button" class={button({ size: "sm" })} onclick={search}>
            Search
          </button>
          <button
            type="button"
            class={button({ size: "sm", variant: "outline" })}
            onclick={() => {
              draft.set("");
              const params = {
                q: "",
                plan: "",
                status: "",
                created: "",
                sort: "created:desc" as SortKey,
              };
              applied.set(params);
              void load({ ...params, ...sortParams(params.sort) }, false);
            }}
          >
            Reset
          </button>
        </div>
        {loading() ? (
          <div
            class={`${skeleton()} ${x(ui.wFull, s.skel)}`}
            role="status"
            aria-label="Loading users"
          />
        ) : error() !== null ? (
          <div class={`${alert({ variant: "destructive" })} ${x(ui.minW0)}`} role="alert">
            <span class={x(ui.minW0)}>{error()}</span>
            <button
              type="button"
              class={button({ size: "sm", variant: "outline" })}
              onclick={search}
            >
              Retry
            </button>
          </div>
        ) : rows().length === 0 ? (
          <div class={`${x(ui.textSm, ui.textCenter, ui.opacity70, ui.minW0, ui.m0, s.py6)}`}>
            No users match.
          </div>
        ) : (
          <div class={`${tableContainer()} ${x(ui.minW0)}`}>
            <table class={table()}>
              <thead class={tableHeader()}>
                <tr class={tableRow()}>
                  <th class={tableHead()}>Email</th>
                  <th class={tableHead()}>Created</th>
                  <th class={tableHead()}>Last active</th>
                  <th class={tableHead()}>Plan</th>
                  <th class={tableHead()}>Apps</th>
                  <th class={tableHead()}>State</th>
                  <th class={tableHead()}>Source</th>
                  <th class={tableHead()}>
                    <span class={x(ui.srOnly)}>Actions</span>
                  </th>
                </tr>
              </thead>
              <tbody class={tableBody()}>
                {rows().map((row) => (
                  <tr class={tableRow()}>
                    <td class={tableCell()} title={row.email}>
                      <span class={x(ui.truncate, ui.fontMono)}>{row.email}</span>
                    </td>
                    <td class={tableCell()}>{when(row.created_at)}</td>
                    <td
                      class={tableCell()}
                      title={
                        row.last_sign_in_at === null
                          ? "never signed in"
                          : `last sign-in ${when(row.last_sign_in_at)}`
                      }
                    >
                      {when(row.last_active_at)}
                    </td>
                    <td class={tableCell()}>
                      <span class={row.plan === "pro" ? badge() : badge({ variant: "outline" })}>
                        {row.plan}
                      </span>
                      {row.plan_status !== null && row.plan_status !== "active" ? (
                        <div
                          class={`${x(ui.textXs, ui.opacity70, ui.minW0, ui.m0, s.mt05)}`}
                          title={`plan status: ${row.plan_status}`}
                        >
                          {row.plan_status}
                        </div>
                      ) : null}
                      {row.has_subscription ? (
                        <div
                          class={`${x(ui.textXs, ui.opacity70, ui.minW0, ui.m0, s.mt05)}`}
                          title="holds a live Stripe subscription"
                        >
                          billed
                        </div>
                      ) : null}
                    </td>
                    <td class={tableCell()}>{row.apps_count}</td>
                    <td class={tableCell()}>
                      {row.banned ? (
                        <span class={badge({ variant: "destructive" })}>banned</span>
                      ) : (
                        <span class={badge({ variant: "outline" })}>active</span>
                      )}
                    </td>
                    <td class={tableCell()} title={sourceTitle(row)}>
                      <span class={x(ui.truncate, ui.textXs)}>{sourceLabel(row)}</span>
                    </td>
                    <td class={tableCell()}>
                      <div class={x(ui.minW0, ui.flex, ui.flexWrap, ui.gap1)}>
                        {row.banned ? (
                          <button
                            type="button"
                            class={button({ size: "xs", variant: "outline" })}
                            onclick={() => openAction({ kind: "unban", email: row.email })}
                          >
                            Unban
                          </button>
                        ) : (
                          <button
                            type="button"
                            class={button({ size: "xs", variant: "outline" })}
                            onclick={() => openAction({ kind: "ban", email: row.email })}
                          >
                            Ban
                          </button>
                        )}
                        <button
                          type="button"
                          class={button({ size: "xs", variant: "destructive" })}
                          onclick={() => openAction({ kind: "delete", email: row.email })}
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
          <div class={`${x(ui.minW0, s.mt2)}`}>
            <button
              type="button"
              class={button({ size: "sm", variant: "outline" })}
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
        <Dialog
          open={true}
          onOpenChange={(open) => {
            if (!open) pending.set(null);
          }}
        >
          <DialogBackdrop class={dialogBackdrop()} />
          <DialogContent
            class={dialogContent({ size: "sm" })}
            aria-label={`Confirm ${action.kind} ${action.email}`}
          >
            <DialogTitle class={dialogTitle()} title={`${action.kind} ${action.email}`}>
              {action.kind === "ban"
                ? `Ban ${action.email}?`
                : action.kind === "unban"
                  ? `Unban ${action.email}?`
                  : `Delete ${action.email}?`}
            </DialogTitle>
            <DialogDescription
              class={`${x(ui.textSm, ui.breakWords, ui.minW0, ui.m0, ui.opacity70)}`}
            >
              {action.kind === "ban"
                ? "Refuses sign-in and parks every owned app as stopped. Cancels a live Stripe subscription immediately (no refund). Audited with your reason."
                : action.kind === "unban"
                  ? "Restores sign-in. Owned apps stay stopped until you restore each one. Audited with your reason."
                  : "Removes the account, apps without collaborators, sessions and usage through the same path as self-deletion, canceling a live Stripe subscription first (no automatic refund). An app with a collaborator passes to its oldest collaborator with an active account instead of deleting. This cannot be undone. Audited with your reason."}
            </DialogDescription>
            <label class={`${field()} ${x(ui.minW0, s.mt3)}`}>
              <span class={label()}>Reason (audited)</span>
              <input
                type="text"
                class={`${input()} ${x(ui.minW0)}`}
                placeholder="spam, chargeback, …"
                value={reason()}
                oninput={(e) => reason.set((e.target as HTMLInputElement).value)}
              />
            </label>
            {action.kind === "delete" ? (
              <label class={`${field()} ${x(ui.minW0, s.mt2)}`}>
                <span class={label()}>Type the account email to confirm</span>
                <input
                  type="text"
                  class={`${input()} ${x(ui.minW0, ui.fontMono)}`}
                  placeholder={action.email}
                  autocomplete="off"
                  value={confirm()}
                  oninput={(e) => confirm.set((e.target as HTMLInputElement).value)}
                />
              </label>
            ) : null}
            {modalError() !== null ? (
              <div
                class={`${alert({ variant: "destructive" })} ${x(ui.minW0, s.mt3)}`}
                role="alert"
              >
                <span class={x(ui.minW0, ui.breakWords, ui.textSm)}>{modalError()}</span>
              </div>
            ) : null}
            <div class={dialogFooter()}>
              <button
                type="button"
                class={button({ size: "sm", variant: "outline" })}
                disabled={busy()}
                onclick={() => pending.set(null)}
              >
                Cancel
              </button>
              <button
                type="button"
                class={button({
                  size: "sm",
                  variant: action.kind === "delete" ? "destructive" : "default",
                })}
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
          </DialogContent>
        </Dialog>
      ) : null}
    </section>
  );
}
