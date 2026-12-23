// Console account views: connections + API keys, usage + plan, account
// hygiene (spec §13.1, wave 2). Every query/mutation runs through
// `actions/account.ts`; the views only call `run` and render.
import * as stylex from "@stylexjs/stylex";
import { atom } from "ilha";
import type { View } from "ilha";

import { alert } from "coatx/alert";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
import { card, cardContent, cardTitle } from "coatx/card";
import { dialogBackdrop, dialogContent, dialogFooter, dialogTitle } from "coatx/dialog";
import { colors } from "coatx/tokens.stylex";
import { field } from "coatx/field";
import { input } from "coatx/input";
import { label } from "coatx/label";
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
import { switchRoot, switchThumb } from "coatx/switch";
import {
  Dialog,
  DialogBackdrop,
  DialogContent,
  DialogDescription,
  DialogTitle,
} from "@ilha/ui-sdk/dialog";
import { Switch, SwitchThumb } from "@ilha/ui-sdk/switch";

import { x, ui } from "../ui.stylex.ts";

import {
  createApiKey,
  createCheckout,
  createPortal,
  deleteAccount,
  revokeApiKey,
  revokeConnection,
  signOutOthers,
  updateAlertPrefs,
} from "../actions/account.ts";
import { timeAgo, CopyButton, promoCodeFromSearch, type Panel } from "../common.tsx";
import {
  when,
  type AccountSummary,
  type AlertPrefs,
  type ApiKeyEntry,
  type ApiKeysSummary,
  type ConnectionEntry,
  type ConnectionsSummary,
} from "../api.ts";
import { CloseIcon } from "../icons.tsx";

const s = stylex.create({
  skelLg: { height: "7rem" },
  skelXl: { height: "16rem" },
  bullets: {
    display: "flex",
    flexDirection: "column",
    gap: "0.25rem",
    listStyle: "disc",
    paddingLeft: "1.25rem",
  },
  colSm20: { "@media (min-width: 640px)": { width: "5rem" } },
  colSm24: { "@media (min-width: 640px)": { width: "6rem" } },
  colSm32: { "@media (min-width: 640px)": { width: "8rem" } },
  hideSm: { "@media (max-width: 639px)": { display: "none" } },
  iconCircle: { backgroundColor: colors.muted, height: "2.75rem", width: "2.75rem" },
  my2: { marginBlock: "0.5rem" },
  progress: { accentColor: colors.primary, width: "100%" },
  py4: { paddingBlock: "1rem" },
  statsGrid2: {
    display: "grid",
    gap: "0.5rem",
    gridTemplateColumns: "minmax(0, 1fr)",
    "@media (min-width: 640px)": { gridTemplateColumns: "repeat(2, minmax(0, 1fr))" },
  },
  statsGrid3: {
    display: "grid",
    gap: "0.5rem",
    gridTemplateColumns: "minmax(0, 1fr)",
    "@media (min-width: 640px)": { gridTemplateColumns: "repeat(3, minmax(0, 1fr))" },
  },
});

function Loading({ label }: { label: string }) {
  return (
    <div class={x(ui.minW0, ui.flexCol, ui.gap3)} role="status" aria-label={label}>
      <div class={`${skeleton()} ${x(ui.wFull, s.skelLg)}`} aria-hidden="true" />
      <div class={`${skeleton()} ${x(ui.wFull, s.skelXl)}`} aria-hidden="true" />
      <span class={x(ui.srOnly)}>Loading…</span>
    </div>
  );
}

function Failed({ message, onRetry }: { message: string; onRetry: () => void }) {
  return (
    <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
      <div class={`${alert({ variant: "destructive" })} ${x(ui.minW0)}`} role="alert">
        <span class={x(ui.minW0, ui.breakWords)}>{message}</span>
      </div>
      <div class={x(ui.minW0)}>
        <button type="button" class={button({ size: "sm", variant: "outline" })} onclick={onRetry}>
          Retry
        </button>
      </div>
    </div>
  );
}

function ShellModal({
  label,
  onClose,
  children,
}: {
  label: string;
  onClose: () => void;
  children?: View;
}) {
  return (
    <Dialog
      open={true}
      onOpenChange={(open) => {
        if (!open) onClose();
      }}
    >
      <DialogBackdrop class={dialogBackdrop()} />
      <DialogContent class={dialogContent({ size: "sm" })} aria-label={label}>
        <div class={x(ui.minW0, ui.flex, ui.itemsStart, ui.justifyBetween, ui.gap2)}>
          <DialogTitle class={`${dialogTitle()} ${x(ui.minW0, ui.flex1)}`}>{label}</DialogTitle>
          <button
            type="button"
            class={`${button({ variant: "ghost", size: "iconSm" })} ${x(ui.shrink0)}`}
            aria-label="Close"
            onclick={onClose}
          >
            <CloseIcon size={14} />
          </button>
        </div>
        {children}
      </DialogContent>
    </Dialog>
  );
}

// --- Connections + API keys --------------------------------------------------

function ConnectionRow({
  entry,
  onRevoke,
}: {
  entry: ConnectionEntry;
  onRevoke: (entry: ConnectionEntry) => void;
}) {
  const label = entry.client_name ?? entry.client_id;
  return (
    <tr class={tableRow()}>
      <td class={tableCell()}>
        <span class={x(ui.block, ui.minW0, ui.truncate, ui.fontMedium)} title={label}>
          {label}
        </span>
        {entry.client_name && (
          <span
            class={x(ui.block, ui.minW0, ui.truncate, ui.textXs, ui.opacity60)}
            title={entry.client_id}
          >
            {entry.client_id}
          </span>
        )}
      </td>
      <td class={`${tableCell()} ${x(ui.truncate, s.hideSm)}`} title={entry.host ?? "—"}>
        {entry.host ?? "—"}
      </td>
      <td class={`${tableCell()} ${x(ui.truncate, s.hideSm)}`} title={entry.scope}>
        {entry.scope}
      </td>
      <td class={tableCell()} title={when(entry.created_at)}>
        {timeAgo(entry.created_at)}
      </td>
      <td class={`${tableCell()} ${x(s.hideSm)}`} title={when(entry.last_used_at)}>
        {entry.last_used_at == null ? "never" : timeAgo(entry.last_used_at)}
      </td>
      <td class={`${tableCell()} ${x(ui.textRight)}`}>
        <button
          type="button"
          class={`${button({ size: "sm", variant: "destructive" })} ${x(ui.shrink0)}`}
          onclick={() => onRevoke(entry)}
        >
          Revoke
        </button>
      </td>
    </tr>
  );
}

function ApiKeyRow({
  entry,
  onRevoke,
}: {
  entry: ApiKeyEntry;
  onRevoke: (entry: ApiKeyEntry) => void;
}) {
  return (
    <tr class={tableRow()}>
      <td
        class={`${tableCell()} ${x(ui.truncate, ui.fontMedium)}`}
        title={entry.name ?? "Unnamed key"}
      >
        {entry.name ?? "Unnamed key"}
      </td>
      <td class={tableCell()}>
        <span
          class={x(ui.fontMono, ui.textXs)}
          title={`Prefix ${entry.prefix} — the full key is never shown again`}
        >
          {entry.prefix}…
        </span>
      </td>
      <td
        class={`${tableCell()} ${x(ui.whitespaceNowrap, s.hideSm)}`}
        title={when(entry.created_at)}
      >
        {timeAgo(entry.created_at)}
      </td>
      <td class={`${tableCell()} ${x(s.hideSm)}`} title={when(entry.last_used_at)}>
        {entry.last_used_at == null ? "never" : timeAgo(entry.last_used_at)}
      </td>
      <td class={`${tableCell()} ${x(ui.textRight)}`}>
        <button
          type="button"
          class={`${button({ size: "sm", variant: "destructive" })} ${x(ui.shrink0)}`}
          onclick={() => onRevoke(entry)}
        >
          Revoke
        </button>
      </td>
    </tr>
  );
}

export function ConnectionsView({
  connections,
  keys,
  onReload,
  onRetry,
}: {
  connections: Panel<ConnectionsSummary>;
  keys: Panel<ApiKeysSummary>;
  onReload: () => void;
  onRetry: () => void;
}) {
  const revokeConn = atom<ConnectionEntry | null>(null);
  const revokeKey = atom<ApiKeyEntry | null>(null);
  const createOpen = atom(false);
  const created = atom<{ prefix: string; api_key: string } | null>(null);
  const busy = atom(false);
  const error = atom<string | null>(null);
  const notice = atom<string | null>(null);

  if (connections.kind === "loading" || keys.kind === "loading") {
    return <Loading label="Loading connections and API keys" />;
  }
  if (connections.kind === "error") {
    return <Failed message={connections.message} onRetry={onRetry} />;
  }
  if (keys.kind === "error") {
    return <Failed message={keys.message} onRetry={onRetry} />;
  }
  const conns = connections.value.connections;
  const list = keys.value.keys;

  async function doRevokeConn(): Promise<void> {
    const target = revokeConn();
    if (!target) {
      return;
    }
    busy.set(true);
    error.set(null);
    try {
      await revokeConnection.run({ id: target.id });
      notice.set(`Revoked access for ${target.client_name ?? target.client_id}.`);
      revokeConn.set(null);
      onReload();
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  async function doRevokeKey(): Promise<void> {
    const target = revokeKey();
    if (!target) {
      return;
    }
    busy.set(true);
    error.set(null);
    try {
      await revokeApiKey.run({ prefix: target.prefix });
      notice.set(`Revoked the key “${target.name ?? target.prefix}”.`);
      revokeKey.set(null);
      onReload();
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  async function doCreate(): Promise<void> {
    const input = document.getElementById("new-key-name") as HTMLInputElement | null;
    busy.set(true);
    error.set(null);
    try {
      const out = await createApiKey.run({ name: (input?.value ?? "").trim() || undefined });
      created.set({ prefix: out.prefix, api_key: out.api_key });
      createOpen.set(false);
      onReload();
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  return (
    <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
      <div class={`${alert()} ${x(ui.minW0)}`} role="note">
        <span class={x(ui.minW0, ui.breakWords)}>
          This browser is signed in with a web session — revoking a connection or key below never
          signs you out here.
        </span>
      </div>
      {notice() && (
        <div class={`${alert()} ${x(ui.minW0)}`} role="status">
          <span class={x(ui.minW0, ui.breakWords)}>{notice()}</span>
        </div>
      )}
      {error() && (
        <div class={`${alert({ variant: "destructive" })} ${x(ui.minW0)}`} role="alert">
          <span class={x(ui.minW0, ui.breakWords)}>{error()}</span>
        </div>
      )}
      <section class={`${card()} ${x(ui.minW0)}`} aria-label="OAuth connections">
        <div class={`${cardContent()} ${x(ui.minW0, ui.flexCol, ui.gap2)}`}>
          <h2 class={`${cardTitle()} ${x(ui.m0)}`}>Connections</h2>
          <p class={x(ui.m0, ui.minW0, ui.textSm, ui.opacity60)}>
            Apps and agents signed in with OAuth on your account. Revoking signs that client out
            everywhere.
          </p>
          {conns.length === 0 ? (
            <p
              class={`${x(ui.m0, ui.minW0, ui.textSm, ui.textCenter, ui.opacity60, s.py4)}`}
              role="status"
            >
              No connections — sign in with Claude, Codex or ChatGPT to add one.
            </p>
          ) : (
            <div class={`${tableContainer()} ${x(ui.minW0)}`}>
              <table class={table()}>
                <thead class={tableHeader()}>
                  <tr class={tableRow()}>
                    <th class={tableHead()} scope="col">
                      Client
                    </th>
                    <th class={`${tableHead()} ${x(s.hideSm)}`} scope="col">
                      Host
                    </th>
                    <th class={`${tableHead()} ${x(s.hideSm)}`} scope="col">
                      Scope
                    </th>
                    <th class={tableHead()} scope="col">
                      Added
                    </th>
                    <th class={`${tableHead()} ${x(s.hideSm)}`} scope="col">
                      Last used
                    </th>
                    <th class={tableHead()} scope="col">
                      <span class={x(ui.srOnly)}>Actions</span>
                    </th>
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {conns.map((entry) => (
                    <ConnectionRow
                      key={entry.id}
                      entry={entry}
                      onRevoke={(target) => {
                        error.set(null);
                        notice.set(null);
                        revokeConn.set(target);
                      }}
                    />
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </div>
      </section>
      <section class={`${card()} ${x(ui.minW0)}`} aria-label="API keys">
        <div class={`${cardContent()} ${x(ui.minW0, ui.flexCol, ui.gap2)}`}>
          <div class={x(ui.minW0, ui.flex, ui.itemsCenter, ui.justifyBetween, ui.gap2)}>
            <h2 class={`${cardTitle()} ${x(ui.m0, ui.minW0, ui.flex1)}`}>API keys</h2>
            <button
              type="button"
              class={`${button({ size: "sm" })} ${x(ui.shrink0)}`}
              onclick={() => {
                error.set(null);
                notice.set(null);
                createOpen.set(true);
              }}
            >
              Create key
            </button>
          </div>
          <p class={x(ui.m0, ui.minW0, ui.textSm, ui.opacity60)}>
            For clients without OAuth: scripts and older agent harnesses. Keys are shown once, at
            creation.
          </p>
          {list.length === 0 ? (
            <p
              class={`${x(ui.m0, ui.minW0, ui.textSm, ui.textCenter, ui.opacity60, s.py4)}`}
              role="status"
            >
              No API keys yet.
            </p>
          ) : (
            <div class={`${tableContainer()} ${x(ui.minW0)}`}>
              <table class={table()}>
                <thead class={tableHeader()}>
                  <tr class={tableRow()}>
                    <th class={tableHead()} scope="col">
                      Name
                    </th>
                    <th class={tableHead()} scope="col">
                      Prefix
                    </th>
                    <th class={`${tableHead()} ${x(s.hideSm)}`} scope="col">
                      Created
                    </th>
                    <th class={`${tableHead()} ${x(s.hideSm)}`} scope="col">
                      Last used
                    </th>
                    <th class={tableHead()} scope="col">
                      <span class={x(ui.srOnly)}>Actions</span>
                    </th>
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {list.map((entry) => (
                    <ApiKeyRow
                      key={entry.id}
                      entry={entry}
                      onRevoke={(target) => {
                        error.set(null);
                        notice.set(null);
                        revokeKey.set(target);
                      }}
                    />
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </div>
      </section>
      {revokeConn() && (
        <ShellModal label="Revoke connection" onClose={() => revokeConn.set(null)}>
          <DialogDescription class={x(ui.textSm, ui.breakWords, ui.minW0, ui.m0)}>
            Revoke access for{" "}
            <strong>{revokeConn()?.client_name ?? revokeConn()?.client_id}</strong>? That client
            signs in again from scratch. This browser stays signed in.
          </DialogDescription>
          <div class={dialogFooter()}>
            <button
              type="button"
              class={button({ variant: "ghost" })}
              disabled={busy()}
              onclick={() => revokeConn.set(null)}
            >
              Cancel
            </button>
            <button
              type="button"
              class={button({ variant: "destructive" })}
              disabled={busy()}
              onclick={() => void doRevokeConn()}
            >
              {busy() ? "Revoking…" : "Revoke access"}
            </button>
          </div>
        </ShellModal>
      )}
      {revokeKey() && (
        <ShellModal label="Revoke API key" onClose={() => revokeKey.set(null)}>
          <DialogDescription class={x(ui.textSm, ui.breakWords, ui.minW0, ui.m0)}>
            Revoke the key “{revokeKey()?.name ?? revokeKey()?.prefix}” (
            <span class={x(ui.fontMono)}>{revokeKey()?.prefix}…</span>)? Clients using it stop
            working at once. This browser stays signed in.
          </DialogDescription>
          <div class={dialogFooter()}>
            <button
              type="button"
              class={button({ variant: "ghost" })}
              disabled={busy()}
              onclick={() => revokeKey.set(null)}
            >
              Cancel
            </button>
            <button
              type="button"
              class={button({ variant: "destructive" })}
              disabled={busy()}
              onclick={() => void doRevokeKey()}
            >
              {busy() ? "Revoking…" : "Revoke key"}
            </button>
          </div>
        </ShellModal>
      )}
      {createOpen() && (
        <ShellModal label="Create API key" onClose={() => createOpen.set(false)}>
          <label class={`${field()} ${x(ui.minW0)}`} for="new-key-name">
            <span class={`${label()} ${x(ui.minW0)}`}>
              <span class={x(ui.truncate)} title="A label shown in the key list">
                Name (optional)
              </span>
            </span>
            <input
              type="text"
              id="new-key-name"
              class={`${input()} ${x(ui.wFull, ui.minW0)}`}
              maxlength="100"
              placeholder="e.g. laptop"
            />
          </label>
          <div class={dialogFooter()}>
            <button
              type="button"
              class={button({ variant: "ghost" })}
              disabled={busy()}
              onclick={() => createOpen.set(false)}
            >
              Cancel
            </button>
            <button
              type="button"
              class={button()}
              disabled={busy()}
              onclick={() => void doCreate()}
            >
              {busy() ? "Creating…" : "Create key"}
            </button>
          </div>
        </ShellModal>
      )}
      {created() && (
        <ShellModal
          label="Key created — copy it now"
          onClose={() => {
            created.set(null);
            notice.set("Key created.");
          }}
        >
          <DialogDescription
            class={`${x(ui.textSm, ui.breakWords, ui.minW0, ui.m0, ui.fontMedium)}`}
          >
            <span class={x(ui.dangerText)}>You won&apos;t see this key again.</span>
          </DialogDescription>
          <p class={`${x(ui.minW0, ui.flex, ui.itemsCenter, ui.gap2, s.my2)}`}>
            <code
              class={x(ui.minW0, ui.flex1, ui.truncate, ui.fontMono, ui.textXs)}
              title={created()?.api_key}
            >
              {created()?.api_key}
            </code>
            <CopyButton value={created()?.api_key ?? ""} label="Copy API key" />
          </p>
          <div class={dialogFooter()}>
            <button
              type="button"
              class={button()}
              onclick={() => {
                created.set(null);
                notice.set("Key created.");
              }}
            >
              Done
            </button>
          </div>
        </ShellModal>
      )}
    </div>
  );
}

// --- Usage + plan ------------------------------------------------------------

function formatBytes(bytes: number): string {
  if (bytes < 1024) {
    return `${bytes} B`;
  }
  const units = ["KB", "MB", "GB", "TB"];
  let value = bytes / 1024;
  let unit = units[0];
  for (const next of units) {
    unit = next;
    if (value < 1024) {
      break;
    }
    value /= 1024;
  }
  return `${value >= 100 ? Math.round(value) : value.toFixed(1)} ${unit}`;
}

function formatMinutes(ms: number): string {
  const minutes = ms / 60_000;
  if (minutes < 1) {
    return `${Math.round(ms / 1000)}s`;
  }
  if (minutes < 60) {
    return `${minutes >= 10 ? Math.round(minutes) : minutes.toFixed(1)} min`;
  }
  return `${(minutes / 60).toFixed(1)} h`;
}

function QuotaBar({
  label,
  used,
  limit,
  hint,
}: {
  label: string;
  used: number;
  limit: number;
  hint: string;
}) {
  const pct = limit > 0 ? Math.min(100, Math.round((used / limit) * 100)) : 0;
  return (
    <div class={x(ui.minW0)}>
      <div class={x(ui.minW0, ui.flex, ui.itemsBaseline, ui.justifyBetween, ui.gap2)}>
        <span class={x(ui.minW0, ui.truncate, ui.textSm, ui.fontMedium)} title={label}>
          {label}
        </span>
        <span class={x(ui.shrink0, ui.fontMono, ui.textSm)} title={hint}>
          {used} / {limit}
        </span>
      </div>
      <progress
        class={x(s.progress)}
        value={used}
        max={Math.max(limit, 1)}
        aria-label={`${label}: ${used} of ${limit}`}
      >
        {pct}%
      </progress>
    </div>
  );
}
export function UsageView({
  panel,
  onRetry,
  startOpen,
  onUpgradeClose,
}: {
  panel: Panel<AccountSummary>;
  onRetry: () => void;
  /** Open the Pro modal on mount: the sidebar Upgrade button links here. */
  startOpen?: boolean;
  /** The modal closed: the shell clears the `?upgrade=1` route flag. */
  onUpgradeClose?: () => void;
}) {
  const upgradeOpen = atom(startOpen ?? false);
  function closeUpgrade(): void {
    upgradeOpen.set(false);
    if (onUpgradeClose) {
      onUpgradeClose();
    }
  }
  const checkoutBusy = atom(false);
  const checkoutError = atom<string | null>(null);
  // A shareable promotion code (`?code=` on the page URL) prefills the
  // dialog below; the human can still type or clear it by hand.
  const promoCode = atom(
    promoCodeFromSearch(typeof window === "undefined" ? "" : window.location.search),
  );
  if (panel.kind === "loading") {
    return <Loading label="Loading usage and plan" />;
  }
  if (panel.kind === "error") {
    return <Failed message={panel.message} onRetry={onRetry} />;
  }
  const summary = panel.value;
  const usage = summary.usage;
  const isPro = summary.plan === "pro";
  const pastDue = summary.plan_status === "past_due";
  const canceled = summary.plan_status === "canceled";
  async function openCheckout(): Promise<void> {
    checkoutBusy.set(true);
    checkoutError.set(null);
    // The tab opens synchronously in the click handler: anything after the
    // await below would be popup-blocked. The blank tab then navigates to
    // the minted URL (opener cleared, so it behaves like rel=noopener).
    const tab = globalThis.open("about:blank", "_blank");
    try {
      const code = promoCode().trim();
      const session = await createCheckout.run(code === "" ? {} : { code });
      closeUpgrade();
      if (tab && !tab.closed) {
        tab.opener = null;
        tab.location.href = session.checkout_url;
      } else {
        globalThis.location.assign(session.checkout_url);
      }
    } catch (err) {
      tab?.close();
      checkoutError.set(err instanceof Error ? err.message : "checkout failed");
    } finally {
      checkoutBusy.set(false);
    }
  }
  async function openPortal(): Promise<void> {
    checkoutBusy.set(true);
    checkoutError.set(null);
    // Same synchronous-tab dance as checkout: post-await window.open
    // would be popup-blocked.
    const tab = globalThis.open("about:blank", "_blank");
    try {
      const session = await createPortal.run(undefined);
      if (tab && !tab.closed) {
        tab.opener = null;
        tab.location.href = session.portal_url;
      } else {
        globalThis.location.assign(session.portal_url);
      }
    } catch (err) {
      tab?.close();
      checkoutError.set(err instanceof Error ? err.message : "portal failed");
    } finally {
      checkoutBusy.set(false);
    }
  }
  return (
    <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
      <section class={`${card()} ${x(ui.minW0)}`} aria-label="Plan">
        <div class={`${cardContent()} ${x(ui.minW0, ui.flexCol, ui.gap2)}`}>
          <div class={x(ui.minW0, ui.flex, ui.flexWrap, ui.itemsCenter, ui.gap2)}>
            <h2 class={`${cardTitle()} ${x(ui.m0, ui.minW0, ui.flex1)}`}>Plan</h2>
            <span
              class={`${isPro ? badge() : badge({ variant: "secondary" })} ${x(ui.shrink0)}`}
              title={`On the ${summary.plan} plan`}
            >
              {summary.plan === "pro" ? "Pro" : "Free"}
            </span>
            {summary.plan_status && (
              <span
                class={`${badge({ variant: "outline" })} ${x(ui.shrink0)}`}
                title={`Plan status: ${summary.plan_status}`}
              >
                {summary.plan_status}
              </span>
            )}
            {!isPro && (
              <button
                type="button"
                class={`${button({ size: "sm" })} ${x(ui.shrink0)}`}
                onclick={() => {
                  checkoutError.set(null);
                  upgradeOpen.set(true);
                }}
              >
                Upgrade
              </button>
            )}
            {isPro && summary.has_customer && summary.billing_enabled && (
              <button
                type="button"
                class={`${button({ size: "sm", variant: "outline" })} ${x(ui.shrink0)}`}
                disabled={checkoutBusy()}
                onclick={() => void openPortal()}
              >
                Manage billing
              </button>
            )}
          </div>
          <p
            class={x(ui.m0, ui.minW0, ui.truncate, ui.textSm, ui.opacity60)}
            title={`Member since ${when(summary.member_since)}`}
          >
            Member since {when(summary.member_since)}
          </p>
          {pastDue && summary.grace_until && (
            <div class={`${alert()} ${x(ui.minW0)}`} role="alert">
              <span class={x(ui.minW0, ui.breakWords, ui.textSm)}>
                Payment failed — update payment details by {when(summary.grace_until)} to keep Pro,
                or the account returns to Free.
              </span>
            </div>
          )}
          {canceled && isPro && (
            <p
              class={x(ui.m0, ui.minW0, ui.truncate, ui.textSm, ui.opacity60)}
              title="Subscription canceled at period end"
            >
              Subscription canceled — Pro until the period ends.
            </p>
          )}
          {canceled && !isPro && (
            <p
              class={x(ui.m0, ui.minW0, ui.truncate, ui.textSm, ui.opacity60)}
              title="Downgraded to Free"
            >
              Downgraded to Free — upgrade to restore Pro.
            </p>
          )}
          {checkoutError() && (
            <div class={`${alert({ variant: "destructive" })} ${x(ui.minW0)}`} role="alert">
              <span class={x(ui.minW0, ui.breakWords, ui.textSm)}>{checkoutError()}</span>
            </div>
          )}
        </div>
      </section>
      <section class={`${card()} ${x(ui.minW0)}`} aria-label="Today's usage">
        <div class={`${cardContent()} ${x(ui.minW0, ui.flexCol, ui.gap4)}`}>
          <h2 class={`${cardTitle()} ${x(ui.m0)}`}>Today</h2>
          <QuotaBar
            label="Code changes"
            used={usage.code_changes_today}
            limit={usage.code_changes_limit}
            hint={`Resets at ${summary.resets_at}`}
          />
          <QuotaBar
            label="Apps owned"
            used={usage.apps_owned}
            limit={usage.apps_limit}
            hint="App slots on your plan"
          />
          {usage.rollbacks.length === 0 ? (
            <p class={x(ui.m0, ui.minW0, ui.textSm, ui.opacity60)}>
              No apps yet — nothing to roll back.
            </p>
          ) : (
            usage.rollbacks.map((row) => (
              <QuotaBar
                key={row.slug}
                label={`Rollbacks · ${row.slug}`}
                used={row.used_today}
                limit={row.limit}
                hint="20 rollbacks per app per day"
              />
            ))
          )}
          <div class={x(ui.minW0)}>
            <div class={x(ui.minW0, ui.flex, ui.itemsBaseline, ui.justifyBetween, ui.gap2)}>
              <span
                class={x(ui.minW0, ui.truncate, ui.textSm, ui.fontMedium)}
                title="Build minutes charged today"
              >
                Build minutes today
              </span>
              <span class={x(ui.shrink0, ui.fontMono, ui.textSm)}>
                {formatMinutes(usage.build_ms_today)}
              </span>
            </div>
            <p class={x(ui.m0, ui.minW0, ui.textXs, ui.opacity60)}>
              {usage.build_minutes_limit} min per day on your plan · Resets at {summary.resets_at}
            </p>
          </div>
        </div>
      </section>
      <section class={`${card()} ${x(ui.minW0)}`} aria-label="This month">
        <div class={`${cardContent()} ${x(ui.minW0, ui.flexCol, ui.gap2)}`}>
          <h2 class={`${cardTitle()} ${x(ui.m0)}`}>This month</h2>
          <dl class={`${x(ui.m0, ui.minW0, s.statsGrid3)}`}>
            <div class={x(ui.minW0)}>
              <dt
                class={x(ui.truncate, ui.textXs, ui.opacity60)}
                title={`App requests served this month (soft cap ${usage.requests_limit.toLocaleString()})`}
              >
                Requests
              </dt>
              <dd
                class={x(ui.m0, ui.truncate, ui.fontMono, ui.textLg)}
                title={`${usage.requests_month} of ${usage.requests_limit} soft cap`}
              >
                {usage.requests_month.toLocaleString()}
              </dd>
            </div>
            <div class={x(ui.minW0)}>
              <dt
                class={x(ui.truncate, ui.textXs, ui.opacity60)}
                title="Largest app storage footprint seen this month"
              >
                Storage peak
              </dt>
              <dd
                class={x(ui.m0, ui.truncate, ui.fontMono, ui.textLg)}
                title={`${usage.storage_peak_bytes} bytes`}
              >
                {formatBytes(usage.storage_peak_bytes)}
              </dd>
            </div>
            <div class={x(ui.minW0)}>
              <dt
                class={x(ui.truncate, ui.textXs, ui.opacity60)}
                title="Outbound traffic from your apps this month"
              >
                Egress
              </dt>
              <dd
                class={x(ui.m0, ui.truncate, ui.fontMono, ui.textLg)}
                title={`${usage.egress_bytes_month} bytes`}
              >
                {formatBytes(usage.egress_bytes_month)}
              </dd>
            </div>
          </dl>
          <p class={x(ui.m0, ui.minW0, ui.textXs, ui.opacity60)}>
            Metered from your apps' traffic. Over the soft cap (
            {usage.requests_limit.toLocaleString()}/month) the apps keep serving; the owner gets one
            upgrade email a month.
          </p>
        </div>
      </section>
      {upgradeOpen() && (
        <ShellModal label="Outer Pro" onClose={closeUpgrade}>
          <ul class={`${x(ui.m0, ui.minW0, ui.textSm, s.bullets)}`}>
            <li>20 app slots, 1,000 code changes and 300 build minutes a day</li>
            <li>Public visibility, 10 collaborators and custom domains</li>
            <li>Code export, R2 file uploads, 30-day log and error history</li>
            <li>Daily backups kept 30 days with any-day restore</li>
            <li>5 GB database, 25 GB files, 5M-request soft cap</li>
            <li>No outer.now badge on your apps</li>
          </ul>
          {summary.billing_enabled ? (
            <div class={x(ui.minW0, ui.flexCol, ui.gap2)}>
              <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm, ui.opacity60)}>
                Pro is $8/month
                {summary.plan === "free" &&
                  summary.launch_discount_active &&
                  " ($4 launch price while the coupon lasts)"}
                , tax calculated at checkout. The plan lifts on your agent's next call after
                payment.
              </p>
              {summary.billing_test_mode && (
                <div class={`${alert()} ${x(ui.minW0)}`} role="note">
                  <span class={x(ui.minW0, ui.breakWords, ui.textSm)}>
                    Test mode: nothing is charged. Pay with card 4242 4242 4242 4242, any future
                    expiry date, any CVC, and any billing address.
                  </span>
                </div>
              )}
              {checkoutError() && (
                <div class={`${alert({ variant: "destructive" })} ${x(ui.minW0)}`} role="alert">
                  <span class={x(ui.minW0, ui.breakWords, ui.textSm)}>{checkoutError()}</span>
                </div>
              )}
              <label class={`${field()} ${x(ui.minW0)}`} for="promo-code">
                <span class={`${label()} ${x(ui.minW0)}`}>
                  <span
                    class={x(ui.truncate)}
                    title="A promotion code from a share link replaces the launch price when it is valid"
                  >
                    Have a code? (optional)
                  </span>
                </span>
                <input
                  type="text"
                  id="promo-code"
                  class={`${input()} ${x(ui.wFull, ui.minW0)}`}
                  maxlength="32"
                  autocomplete="off"
                  spellcheck={false}
                  placeholder="e.g. EXAMPLE-CODE"
                  value={promoCode()}
                  oninput={(e: Event) => promoCode.set((e.target as HTMLInputElement).value)}
                />
              </label>
              <div class={dialogFooter()}>
                <button
                  type="button"
                  class={button({ variant: "outline" })}
                  disabled={checkoutBusy()}
                  onclick={closeUpgrade}
                >
                  Not now
                </button>
                <button
                  type="button"
                  class={button()}
                  disabled={checkoutBusy()}
                  onclick={() => void openCheckout()}
                >
                  {checkoutBusy() ? "Opening…" : "Upgrade to Pro"}
                </button>
              </div>
            </div>
          ) : (
            <div class={x(ui.minW0, ui.flexCol, ui.gap2)}>
              <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm, ui.opacity60)}>
                Pro is $8/month. Billing isn't wired up yet — there is nothing to pay today, and
                this button goes nowhere on purpose.
              </p>
              <div class={dialogFooter()}>
                <button type="button" class={button()} onclick={closeUpgrade}>
                  Got it
                </button>
              </div>
            </div>
          )}
        </ShellModal>
      )}
    </div>
  );
}

function EmailAlertsCard({
  prefs,
  isAdmin,
  onSaved,
  onError,
}: {
  prefs: AlertPrefs;
  isAdmin: boolean;
  onSaved: (prefs: AlertPrefs) => void;
  onError: (message: string) => void;
}) {
  const busy = atom(false);
  const rows: { key: keyof AlertPrefs; label: string; hint: string; adminOnly?: boolean }[] = [
    {
      key: "deploy_failed",
      label: "Deploy failures",
      hint: "One email per app per hour when a deploy fails, at most 5 a day across your apps.",
    },
    {
      key: "error_spike",
      label: "Error spikes",
      hint: "At most one email per app every 6 hours when errors spike, at most 5 a day across your apps.",
    },
    {
      key: "quota",
      label: "Quota thresholds",
      hint: "One email per day when daily code changes hit 80% and 100%.",
    },
    {
      key: "inactivity",
      label: "Inactivity reminders",
      hint: "One email each at 30, 7, and 1 day before a Free app is deleted for inactivity. Deletion still happens on schedule — this only stops the warnings.",
    },
    {
      key: "billing",
      label: "Billing and deletion warnings",
      hint: "Pro payment failures, Pro ending, and warnings before a stopped app is deleted. Turning this off stops payment and deletion warnings; plan changes still happen on schedule.",
    },
    {
      key: "collaboration",
      label: "Invites and ownership",
      hint: "When someone adds you to an app, or ownership of an app passes to you.",
    },
    {
      key: "app_messages",
      label: "Messages from your apps",
      hint: "One switch for notification emails from every app, including ones you join later. Per-app switches stay for finer control.",
    },
    {
      key: "ops",
      label: "Operator alerts",
      hint: "Platform pages for Outer admins, at most one per alert per day.",
      adminOnly: true,
    },
    {
      key: "moderation",
      label: "Moderation decisions",
      hint: "When Outer's review holds, suspends, or lifts the hold on one of your apps.",
    },
  ];

  async function flip(key: keyof AlertPrefs, value: boolean): Promise<void> {
    busy.set(true);
    try {
      onSaved(await updateAlertPrefs.run({ [key]: value }));
      turnedAllOff.set(false);
    } catch (err: unknown) {
      onError(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  async function turnAllOff(): Promise<void> {
    busy.set(true);
    try {
      onSaved(await updateAlertPrefs.run({ all_off: true }));
      turnedAllOff.set(true);
    } catch (err: unknown) {
      onError(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  const turnedAllOff = atom(false);
  const confirmOffOpen = atom(false);
  const visible = rows.filter((row) => !row.adminOnly || isAdmin);

  return (
    <section
      id="email-notifications"
      class={`${card()} ${x(ui.minW0)}`}
      aria-label="Email notifications"
    >
      <div class={`${cardContent()} ${x(ui.minW0, ui.flexCol, ui.gap3)}`}>
        <h2 class={`${cardTitle()} ${x(ui.m0)}`}>Email notifications</h2>
        <p class={x(ui.m0, ui.minW0, ui.textSm, ui.opacity60)}>
          Choose which emails you get. You can also unsubscribe from the link in any email.
        </p>
        {visible.map((row) => (
          <label
            class={x(
              ui.minW0,
              ui.flex,
              ui.cursorPointer,
              ui.itemsStart,
              ui.justifyBetween,
              ui.gap3,
            )}
            key={row.key}
          >
            <span class={x(ui.minW0)}>
              <span
                class={x(ui.block, ui.minW0, ui.truncate, ui.textSm, ui.fontMedium)}
                title={row.label}
              >
                {row.label}
              </span>
              <span
                class={x(ui.block, ui.minW0, ui.breakWords, ui.textXs, ui.opacity60)}
                title={row.hint}
              >
                {row.hint}
              </span>
            </span>
            <Switch
              checked={prefs[row.key]}
              disabled={busy()}
              onCheckedChange={(value) => void flip(row.key, value)}
              aria-label={row.label}
              class={(st) => switchRoot({ checked: st.checked })}
            >
              <SwitchThumb class={(st) => switchThumb({ checked: st.checked })} />
            </Switch>
          </label>
        ))}
        <p class={x(ui.m0, ui.minW0, ui.textXs, ui.opacity60)}>
          Sign-in codes are only ever sent when you ask for one, and carry no unsubscribe link.
        </p>
        <div class={x(ui.minW0)}>
          <button
            type="button"
            class={`${button({ size: "sm", variant: "outline" })} ${x(ui.shrink0)}`}
            disabled={busy()}
            onclick={() => confirmOffOpen.set(true)}
          >
            Turn off all email
          </button>
          {turnedAllOff() && (
            <p class={x(ui.m0, ui.minW0, ui.textXs, ui.opacity60)}>
              Every email switch is now off. Flip any switch back on to hear from us again.
            </p>
          )}
        </div>
        {confirmOffOpen() && (
          <ShellModal label="Turn off all email?" onClose={() => confirmOffOpen.set(false)}>
            <DialogDescription class={x(ui.textSm, ui.breakWords, ui.minW0, ui.m0)}>
              You will stop getting warnings before an app is deleted, payment problems, and
              moderation decisions. Sign-in codes still arrive — they are only ever sent when you
              ask for one.
            </DialogDescription>
            <div class={dialogFooter()}>
              <button
                type="button"
                class={button({ variant: "ghost" })}
                disabled={busy()}
                onclick={() => confirmOffOpen.set(false)}
              >
                Keep my emails
              </button>
              <button
                type="button"
                class={button()}
                disabled={busy()}
                onclick={() => {
                  confirmOffOpen.set(false);
                  void turnAllOff();
                }}
              >
                {busy() ? "Turning off…" : "Turn everything off"}
              </button>
            </div>
          </ShellModal>
        )}
      </div>
    </section>
  );
}

// --- Account -----------------------------------------------------------------

export function AccountView({
  panel,
  onRetry,
}: {
  panel: Panel<AccountSummary>;
  onRetry: () => void;
}) {
  const signOutOpen = atom(false);
  const deleteOpen = atom(false);
  const typed = atom("");
  const busy = atom(false);
  const error = atom<string | null>(null);
  const notice = atom<string | null>(null);

  if (panel.kind === "loading") {
    return <Loading label="Loading account" />;
  }
  if (panel.kind === "error") {
    return <Failed message={panel.message} onRetry={onRetry} />;
  }
  const summary = panel.value;

  async function doSignOutOthers(): Promise<void> {
    busy.set(true);
    error.set(null);
    try {
      const out = await signOutOthers.run();
      notice.set(
        out.signed_out === 0
          ? "No other sessions — only this browser is signed in."
          : `Signed out ${out.signed_out} other session${out.signed_out === 1 ? "" : "s"}.`,
      );
      signOutOpen.set(false);
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  async function doDelete(): Promise<void> {
    busy.set(true);
    error.set(null);
    try {
      await deleteAccount.run({ confirm: typed().trim() });
      globalThis.location.assign("/console/sign-in");
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  const jumped = atom(false);
  // Mail footers link here with `#email-notifications`: the section
  // renders after the async account load, long after the browser's own
  // fragment scroll fired, so scroll after mount when the hash names it.
  // The element may not be committed yet on this pass, so retry on
  // animation frames (bounded) rather than once.
  if (
    !jumped() &&
    typeof globalThis.location !== "undefined" &&
    globalThis.location.hash === "#email-notifications" &&
    typeof globalThis.requestAnimationFrame !== "undefined"
  ) {
    jumped.set(true);
    let tries = 0;
    const tick = () => {
      const el = globalThis.document.getElementById("email-notifications");
      if (el) {
        el.scrollIntoView({ block: "start" });
      } else if (tries++ < 30) {
        globalThis.requestAnimationFrame(tick);
      }
    };
    globalThis.requestAnimationFrame(tick);
  }

  const typedMatches = typed().trim().toLowerCase() === summary.email.toLowerCase();

  return (
    <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
      {notice() && (
        <div class={`${alert()} ${x(ui.minW0)}`} role="status">
          <span class={x(ui.minW0, ui.breakWords)}>{notice()}</span>
        </div>
      )}
      {error() && (
        <div class={`${alert({ variant: "destructive" })} ${x(ui.minW0)}`} role="alert">
          <span class={x(ui.minW0, ui.breakWords)}>{error()}</span>
        </div>
      )}
      <section class={`${card()} ${x(ui.minW0)}`} aria-label="Account">
        <div class={`${cardContent()} ${x(ui.minW0, ui.flexCol, ui.gap2)}`}>
          <h2 class={`${cardTitle()} ${x(ui.m0)}`}>Account</h2>
          <dl class={`${x(ui.m0, ui.minW0, s.statsGrid2)}`}>
            <div class={x(ui.minW0)}>
              <dt class={x(ui.truncate, ui.textXs, ui.opacity60)}>Email</dt>
              <dd class={x(ui.m0, ui.minW0, ui.truncate)} title={summary.email}>
                {summary.email}
              </dd>
            </div>
            <div class={x(ui.minW0)}>
              <dt class={x(ui.truncate, ui.textXs, ui.opacity60)}>Member since</dt>
              <dd class={x(ui.m0, ui.minW0, ui.truncate)} title={when(summary.member_since)}>
                {when(summary.member_since)}
              </dd>
            </div>
          </dl>
          <div class={x(ui.minW0)}>
            <button
              type="button"
              class={`${button({ size: "sm", variant: "outline" })} ${x(ui.shrink0)}`}
              onclick={() => {
                error.set(null);
                notice.set(null);
                signOutOpen.set(true);
              }}
            >
              Sign out of all other sessions
            </button>
          </div>
        </div>
      </section>
      <EmailAlertsCard
        prefs={summary.alerts}
        isAdmin={summary.is_admin}
        onSaved={(prefs) => {
          summary.alerts = prefs;
          notice.set("Email notification settings saved.");
        }}
        onError={(message) => error.set(message)}
      />
      <section class={`${card()} ${x(ui.minW0)}`} aria-label="Danger zone">
        <div class={`${cardContent()} ${x(ui.minW0, ui.flexCol, ui.gap2)}`}>
          <h2 class={`${cardTitle()} ${x(ui.m0, ui.dangerText)}`}>Danger zone</h2>
          <p class={x(ui.m0, ui.minW0, ui.textSm, ui.opacity70)}>
            Deleting your account removes your apps and signs every session out. Apps shared with
            you stay with their owners, and an app you own passes to its oldest collaborator with an
            active account instead of deleting. This cannot be undone.
          </p>
          <div class={x(ui.minW0)}>
            <button
              type="button"
              class={`${button({ size: "sm", variant: "destructive" })} ${x(ui.shrink0)}`}
              onclick={() => {
                error.set(null);
                notice.set(null);
                typed.set("");
                deleteOpen.set(true);
              }}
            >
              Delete account
            </button>
          </div>
        </div>
      </section>
      {signOutOpen() && (
        <ShellModal label="Sign out other sessions" onClose={() => signOutOpen.set(false)}>
          <DialogDescription class={x(ui.textSm, ui.breakWords, ui.minW0, ui.m0)}>
            Sign out every other browser and device on this account? This browser stays signed in.
          </DialogDescription>
          <div class={dialogFooter()}>
            <button
              type="button"
              class={button({ variant: "ghost" })}
              disabled={busy()}
              onclick={() => signOutOpen.set(false)}
            >
              Cancel
            </button>
            <button
              type="button"
              class={button()}
              disabled={busy()}
              onclick={() => void doSignOutOthers()}
            >
              {busy() ? "Signing out…" : "Sign out others"}
            </button>
          </div>
        </ShellModal>
      )}
      {deleteOpen() && (
        <ShellModal label="Delete account" onClose={() => deleteOpen.set(false)}>
          <DialogDescription class={x(ui.textSm, ui.breakWords, ui.minW0, ui.m0)}>
            This deletes your apps with no collaborator, passes an app with a collaborator to its
            oldest collaborator with an active account, and deletes API keys and connections,
            signing every session out. A live Pro subscription is canceled at once (no automatic
            refund). Type your email to confirm.
          </DialogDescription>
          <label class={`${field()} ${x(ui.minW0)}`} for="delete-confirm-email">
            <span class={`${label()} ${x(ui.minW0)}`}>
              <span class={x(ui.truncate)} title="Type your email exactly">
                Email
              </span>
            </span>
            <input
              type="email"
              id="delete-confirm-email"
              class={`${input()} ${x(ui.wFull, ui.minW0)}`}
              maxlength="320"
              placeholder={summary.email}
              value={typed()}
              oninput={(e: Event) => typed.set((e.target as HTMLInputElement).value)}
            />
          </label>
          <div class={dialogFooter()}>
            <button
              type="button"
              class={button({ variant: "ghost" })}
              disabled={busy()}
              onclick={() => deleteOpen.set(false)}
            >
              Cancel
            </button>
            <button
              type="button"
              class={button({ variant: "destructive" })}
              disabled={busy() || !typedMatches}
              onclick={() => void doDelete()}
            >
              {busy() ? "Deleting…" : "Delete my account"}
            </button>
          </div>
        </ShellModal>
      )}
    </div>
  );
}
