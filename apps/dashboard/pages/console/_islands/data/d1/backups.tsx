// D1 Backups tab: the database's stored dumps (time, size), a .sql
// download, a "Back up now" button, and restore behind a consequential
// modal. Lists and mutations run through the registered d1_backup_*
// actions; the download is a plain anchor (the session cookie
// authenticates the GET, same-origin).

import * as stylex from "@stylexjs/stylex";
import { atom } from "ilha";
import { alert } from "coatx/alert";
import { button } from "coatx/button";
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
  d1run,
  type D1Backup,
  type D1BackupNowInput,
  type D1BackupNowOutput,
  type D1BackupRestoreInput,
  type D1BackupRestoreOutput,
  type D1BackupsInput,
  type D1BackupsOutput,
} from "../../actions/data-d1.ts";
import {
  ConfirmModal,
  DataEmptyState,
  formatBytes,
  formatDateTime,
  Toaster,
  useToasts,
} from "../shared.tsx";
import { ui, x } from "../../ui.stylex.ts";

const s = stylex.create({
  skFull: {
    width: "100%",
  },
  sk8: {
    height: "2rem",
  },
  sk24: {
    height: "6rem",
  },
  // The Size column hides on small screens (its value moves inline under
  // the timestamp); the actions gap widens at the same breakpoint.
  hideUnderSm: {
    display: "none",
    "@media (min-width: 40rem)": {
      display: "table-cell",
    },
  },
  showUnderSm: {
    display: "block",
    "@media (min-width: 40rem)": {
      display: "none",
    },
  },
  nowrapFromSm: {
    "@media (min-width: 40rem)": {
      whiteSpace: "nowrap",
    },
  },
  actions: {
    gap: "0.25rem",
    "@media (min-width: 40rem)": {
      gap: "0.5rem",
    },
  },
});

type BackupsState =
  | { kind: "loading" }
  | { kind: "error"; message: string }
  | { kind: "ready"; value: D1Backup[] };

const downloadUrl = (slug: string, binding: string, id: string): string =>
  `/api/console/apps/${encodeURIComponent(slug)}/data/d1/${encodeURIComponent(binding)}/backups/${encodeURIComponent(id)}/download`;

/** Restore confirmation modal: names the backup, warns the live tables are
 * replaced, and notes the fresh backup taken first. The shared
 * `ConfirmModal` (conditionally rendered, no dialog API), with restore
 * wording on the confirm button. */
const RestoreDialog = ({
  backup,
  slug,
  binding,
  onClose,
  onRestored,
}: {
  backup: D1Backup;
  slug: string;
  binding: string;
  onClose: () => void;
  onRestored: (freshId: string) => void;
}) => {
  const busy = atom(false);
  const error = atom("");

  const restore = () => {
    busy.set(true);
    error.set("");
    const input: D1BackupRestoreInput = {
      slug,
      binding,
      backup_id: backup.id,
      confirm: backup.id,
    };
    d1run<D1BackupRestoreInput, D1BackupRestoreOutput>("d1_backup_restore", input).then(
      (value) => {
        onRestored(value.backup.id);
      },
      (failure: unknown) => {
        busy.set(false);
        error.set(failure instanceof Error ? failure.message : String(failure));
      },
    );
  };

  return (
    <ConfirmModal
      busy={busy()}
      busyLabel="Restoring…"
      confirmLabel="Restore backup"
      title="Restore this backup?"
      consequence={`This replaces the live ${binding} tables with the dump from ${formatDateTime(new Date(backup.created_at))} (${formatBytes(backup.size_bytes)}). A fresh backup is taken first, so a bad restore is itself restorable.`}
      error={error()}
      onCancel={onClose}
      onConfirm={restore}
    />
  );
};
/** The Backups tab for one binding: dump list, download, back up now, restore. */
export const BackupsPanel = ({
  binding,
  canWrite,
  slug,
}: {
  binding: string;
  canWrite: boolean;
  slug: string;
}) => {
  const state = atom<BackupsState>({ kind: "loading" });
  const generation = atom(0);
  const started = atom("");
  const backingUp = atom(false);
  const restoring = atom<D1Backup | null>(null);
  const { notify: onToast, toasts } = useToasts();

  const listKey = `${slug}:${binding}:${generation()}`;
  if (started() !== listKey) {
    started.set(listKey);
    const input: D1BackupsInput = { slug, binding };
    d1run<D1BackupsInput, D1BackupsOutput>("d1_backups", input).then(
      (value) => {
        if (started() === listKey) {
          state.set({ kind: "ready", value: value.backups });
        }
      },
      (failure: unknown) => {
        if (started() === listKey) {
          state.set({
            kind: "error",
            message: failure instanceof Error ? failure.message : String(failure),
          });
        }
      },
    );
  }

  const refresh = () => {
    generation.set(generation() + 1);
  };

  const backupNow = () => {
    backingUp.set(true);
    const input: D1BackupNowInput = { slug, binding };
    d1run<D1BackupNowInput, D1BackupNowOutput>("d1_backup_now", input).then(
      (value) => {
        backingUp.set(false);
        onToast(`Backed up (${formatBytes(value.backup.size_bytes)}).`);
        refresh();
      },
      (failure: unknown) => {
        backingUp.set(false);
        onToast(failure instanceof Error ? failure.message : String(failure));
      },
    );
  };

  const current = state();

  return (
    <div class={x(ui.flexCol, ui.minH0, ui.flex1, ui.gap3, ui.p4)}>
      <div class={x(ui.flexRow, ui.flexWrap, ui.itemsCenter, ui.gap2)}>
        <p class={x(ui.m0, ui.textSm, ui.mutedText)}>
          Daily dumps for active apps (a request or deploy in the last 24 h), newest 3 kept (Pro:
          30, any day restorable). Downloads are full .sql restores.
        </p>
        {canWrite ? (
          <button
            type="button"
            class={`${button({ size: "sm", disabled: backingUp() })} ${x(ui.mlAuto)}`}
            disabled={backingUp()}
            onclick={backupNow}
          >
            {backingUp() ? "Backing up…" : "Back up now"}
          </button>
        ) : null}
      </div>
      {current.kind === "error" ? (
        <div class={alert({ variant: "destructive" })} role="alert">
          <span class={x(ui.minW0)}>{current.message}</span>
          <button
            type="button"
            class={`${button({ variant: "secondary", size: "sm" })} ${x(ui.mlAuto)}`}
            onclick={refresh}
          >
            Retry
          </button>
        </div>
      ) : current.kind === "loading" ? (
        <div class={x(ui.flexCol, ui.minH0, ui.flex1, ui.gap2)}>
          <span class={`${skeleton()} ${x(s.skFull, s.sk8)}`} />
          <span class={`${skeleton()} ${x(s.skFull, s.sk24)}`} />
        </div>
      ) : current.value.length === 0 ? (
        <DataEmptyState
          title="No backups yet"
          hint="The first daily dump hasn't landed, or past dumps aged out. Back up now to take one immediately."
          action={
            canWrite ? (
              <button
                type="button"
                class={button({ variant: "secondary", size: "sm", disabled: backingUp() })}
                disabled={backingUp()}
                onclick={backupNow}
              >
                {backingUp() ? "Backing up…" : "Back up now"}
              </button>
            ) : undefined
          }
        />
      ) : (
        <div class={tableContainer()}>
          <table class={table()}>
            <thead class={tableHeader()}>
              <tr class={tableRow()}>
                <th class={tableHead()} scope="col">
                  Taken
                </th>
                <th class={`${tableHead()} ${x(s.hideUnderSm)}`} scope="col">
                  Size
                </th>
                <th class={tableHead()} scope="col">
                  <span class={x(ui.srOnly)}>Actions</span>
                </th>
              </tr>
            </thead>
            <tbody class={tableBody()}>
              {current.value.map((backup) => (
                <tr key={backup.id} class={tableRow()}>
                  <td
                    class={`${tableCell()} ${x(ui.tabularNums, s.nowrapFromSm)}`}
                    title={new Date(backup.created_at).toISOString()}
                  >
                    {formatDateTime(new Date(backup.created_at))}
                    <span class={`${x(ui.textXs, ui.mutedText, s.showUnderSm)}`}>
                      {formatBytes(backup.size_bytes)}
                    </span>
                  </td>
                  <td
                    class={`${tableCell()} ${x(ui.whitespaceNowrap, ui.tabularNums, s.hideUnderSm)}`}
                  >
                    {formatBytes(backup.size_bytes)}
                  </td>
                  <td class={`${tableCell()} ${x(ui.whitespaceNowrap)}`}>
                    <div class={x(ui.flexRow, ui.justifyEnd, s.actions)}>
                      <a
                        class={button({ variant: "ghost", size: "sm" })}
                        href={downloadUrl(slug, binding, backup.id)}
                        download
                      >
                        Download
                      </a>
                      {canWrite ? (
                        <button
                          type="button"
                          class={button({ variant: "ghost", size: "sm" })}
                          onclick={() => restoring.set(backup)}
                        >
                          Restore
                        </button>
                      ) : null}
                    </div>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      {restoring() === null || !canWrite ? null : (
        <RestoreDialog
          backup={restoring() as D1Backup}
          slug={slug}
          binding={binding}
          onClose={() => restoring.set(null)}
          onRestored={(freshId) => {
            restoring.set(null);
            onToast(`Restored. A fresh backup was taken first (${freshId.slice(0, 8)}…).`);
            refresh();
          }}
        />
      )}
      <Toaster toasts={toasts()} />
    </div>
  );
};
