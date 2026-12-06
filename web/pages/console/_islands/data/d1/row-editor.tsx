// The right-side row editor: raw-text fields (never typed inputs — see
// ../d1-values), NULL toggles, Now/Format helpers, foreign-key jumps,
// dirty tracking and an inline discard guard. Mounted per open row, so its
// draft state starts fresh every time. Ported from Noite's
// `lib/storage/d1/row-editor.tsx` (noite@58a977a); reads and writes run
// through the registered actions, and the Noite-only capability and lock
// plumbing is gone (owner-only console).

import * as stylex from "@stylexjs/stylex";
import { atom } from "ilha";
import type { View } from "ilha";
import {
  SegmentedControl,
  SegmentedControlItem,
} from "@ilha/ui-sdk/segmented-control";
import { alert } from "coatx/alert";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
import { input } from "coatx/input";
import {
  segmentedControl,
  segmentedControlItem,
} from "coatx/segmented-control";
import { sheetBackdrop, sheetContent } from "coatx/sheet";
import { textarea } from "coatx/textarea";
import { colors } from "coatx/tokens.stylex";

import { d1run } from "../../actions/data-d1.ts";
import type {
  D1WriteInput,
} from "../../actions/data-d1.ts";
import { timeAgo } from "../../common.tsx";
import { ui, x } from "../../ui.stylex.ts";
import { formatDateTime } from "../shared.tsx";
import { CloseIcon } from "../../icons.tsx";
import type {
  D1Cell,
  D1Column,
  D1ForeignKey,
  D1Key,
  D1TableSchema,
} from "./types.ts";
import {
  cellFromDraft,
  draftDiffers,
  draftFromCell,
  formatJson,
  isBlobText,
  isBoolType,
  isTimestampColumn,
  jsonValid,
  keyFor,
  nowValue,
  parseTimestamp,
  prefersTextarea,
  timestampKind,
  writeValues,
} from "./d1-values.ts";
import type { FieldDraft, FieldDrafts } from "./d1-values.ts";

/** A guard pending the user's discard decision. */
type Pending =
  | { kind: "close" }
  | { column: string; kind: "fk"; table: string; value: D1Cell };

/** Fresh drafts for one open row. INSERT starts every field empty and
 * untouched (omitted from the write, so the DDL default applies); a NULL
 * toggle is an explicit, touched choice. */
const initialDrafts = (
  columns: readonly D1Column[],
  row: Record<string, D1Cell> | null,
): FieldDrafts => {
  const drafts: FieldDrafts = {};

  for (const column of columns) {
    drafts[column.name] = draftFromCell(
      row === null ? "" : (row[column.name] ?? null),
    );
  }

  return drafts;
};

/** A field control the user can actually type into (the focus target when the
 * row editor opens). */
const FIELD_SELECTOR =
  'input[id^="d1-field-"]:not(:disabled), textarea[id^="d1-field-"]:not(:disabled)';

/** The primary-key badge: position only when the key is composite. */
const pkBadgeFor = (column: D1Column, pkCount: number): string | null => {
  if (column.pk === 0) {
    return null;
  }

  return pkCount > 1 ? `PK ${column.pk}` : "PK";
};

const s = stylex.create({
  // Field badges read as metadata next to the label.
  badgeSub: {
    fontWeight: 400,
    opacity: 0.7,
  },
  // The native NULL checkbox: accent-colored, no coatx checkbox recipe
  // applies (those target ui-sdk Checkbox roots).
  check: {
    accentColor: colors.primary,
    height: "1rem",
    width: "1rem",
  },
  nullLabel: {
    alignItems: "center",
    cursor: "pointer",
    display: "inline-flex",
    fontSize: "0.75rem",
    lineHeight: "1rem",
    gap: "0.25rem",
    marginLeft: "auto",
    opacity: 0.7,
    paddingBlock: 0,
  },
  legend: {
    alignItems: "center",
    display: "flex",
    flexWrap: "wrap",
    gap: "0.25rem",
    paddingBlock: 0,
    width: "100%",
  },
  monoField: {
    fontFamily: `"Geist Mono Variable", ui-monospace, "SF Mono", "Cascadia Code", Menlo, Consolas, monospace`,
    fontSize: "0.75rem",
    lineHeight: "1rem",
    width: "100%",
  },
  helpers: {
    paddingTop: "0.25rem",
  },
  fieldClean: {
    paddingBlock: "0.5rem",
  },
  fieldDirty: {
    backgroundColor: colors.muted,
    borderInlineStartWidth: "4px",
    borderInlineStartStyle: "solid",
    borderInlineStartColor: colors.border,
    borderRadius: "0.5rem",
    paddingBlock: "0.5rem",
    paddingInlineEnd: "0.5rem",
    paddingInlineStart: "0.75rem",
  },
  // The native `<dialog>` becomes a right-anchored sheet (daisy's
  // modal-end). coatx's sheet pairs with the ui-sdk Drawer, but the native
  // element keeps the Escape/backdrop/focus contract for free.
  editor: {
    borderWidth: 0,
    height: "100dvh",
    margin: 0,
    maxHeight: "100dvh",
    maxWidth: "36rem",
    padding: 0,
  },
  sheet: {
    backgroundColor: colors.card,
    color: colors.cardForeground,
    display: "flex",
    flexDirection: "column",
    height: "100%",
    overflow: "hidden",
    width: "100%",
  },
  hairlineBottom: {
    borderBottomWidth: "1px",
    borderBottomStyle: "solid",
    borderBottomColor: colors.border,
  },
  hairlineTop: {
    borderTopWidth: "1px",
    borderTopStyle: "solid",
    borderTopColor: colors.border,
  },
  noOutline: {
    outlineStyle: "none",
  },
  scrollY: {
    overflowY: "auto",
  },
});

const Badge = ({ children }: { children: View }) => (
  <span class={`${badge()} ${x(s.badgeSub)}`}>{children}</span>
);

/** The field's name and its badges (type, PK, NOT NULL, default, FK, note)
 * plus the NULL toggle for a nullable, editable column. */
const FieldLegend = ({
  column,
  disabled,
  draft,
  fk,
  inputId,
  note,
  onToggleNull,
  pkBadge,
}: {
  column: D1Column;
  disabled: boolean;
  draft: FieldDraft;
  fk: D1ForeignKey | undefined;
  inputId: string;
  note: string | null;
  onToggleNull: (isNull: boolean) => void;
  /** `PK` for a single-column key, `PK n` when the key is composite. */
  pkBadge: string | null;
}) => (
  <legend class={x(s.legend)}>
    <label class={x(ui.fontMedium)} for={inputId}>
      {column.name}
    </label>
    {column.type === "" ? null : <Badge>{column.type}</Badge>}
    {pkBadge === null ? null : <Badge>{pkBadge}</Badge>}
    {column.not_null ? <Badge>NOT NULL</Badge> : null}
    {column.default_value === null ? null : (
      <Badge>{`default ${column.default_value}`}</Badge>
    )}
    {fk === undefined ? null : <Badge>{`FK → ${fk.table}.${fk.to}`}</Badge>}
    {note === null ? null : <Badge>{note}</Badge>}
    {column.not_null || disabled ? null : (
      <label class={x(s.nullLabel)}>
        <input
          class={x(s.check)}
          type="checkbox"
          checked={draft.isNull}
          onchange={(event) => {
            onToggleNull(event.currentTarget.checked);
          }}
        />
        NULL
      </label>
    )}
  </legend>
);

/** The editor control for one field: a 0/1 toggle for booleans, an
 * auto-growing textarea for long/multiline/JSON values, else a raw text
 * input. Never a typed `date`/`number` input: those sanitize a value the
 * browser rejects (an ISO stamp with Z + milliseconds, an epoch int, a
 * non-numeric string in a numeric column) to "" and the field would render
 * empty while the row holds a value. */
const FieldValue = ({
  column,
  disabled,
  draft,
  inputId,
  onChange,
}: {
  column: D1Column;
  disabled: boolean;
  draft: FieldDraft;
  inputId: string;
  onChange: (patch: Partial<FieldDraft>) => void;
}) => {
  const value = draft.text;
  const fieldDisabled = disabled || draft.isNull;

  if (isBoolType(column.type) && !disabled) {
    const selected = !draft.isNull && (value === "0" || value === "1") ? value : null;
    return (
      <SegmentedControl
        aria-label={`${column.name} value`}
        value={selected}
        onValueChange={(next) => {
          if (next === "0" || next === "1") {
            onChange({ isNull: false, text: next, touched: true });
          }
        }}
        class={`${segmentedControl({ fullWidth: true })} ${x(ui.wFull)}`}
      >
        {(["0", "1"] as const).map((digit) => (
          <SegmentedControlItem
            key={digit}
            value={digit}
            aria-pressed={!draft.isNull && value === digit ? "true" : "false"}
            class={(state) =>
              segmentedControlItem({ checked: state.checked })
            }
          >
            {digit}
          </SegmentedControlItem>
        ))}
      </SegmentedControl>
    );
  }

  if (!draft.isNull && prefersTextarea(value)) {
    return (
      <textarea
        id={inputId}
        class={`${textarea()} ${x(s.monoField)}`}
        rows={String(Math.min(Math.max(value.split("\n").length, 2), 12))}
        disabled={fieldDisabled}
        value={value}
        oninput={(event) => {
          onChange({ text: event.currentTarget.value, touched: true });
        }}
      />
    );
  }

  return (
    <input
      id={inputId}
      class={`${input()} ${x(s.monoField)}`}
      type="text"
      disabled={fieldDisabled}
      placeholder={draft.isNull ? "NULL" : undefined}
      value={value}
      oninput={(event) => {
        onChange({ text: event.currentTarget.value, touched: true });
      }}
    />
  );
};

/** The per-column helpers that never reformat an untouched value: Now (in
 * the field's existing format), JSON pretty-print/validation, the foreign-key
 * jump, and the local-time hint. */
const FieldHelpers = ({
  column,
  disabled,
  draft,
  fk,
  onChange,
  onOpenFk,
  original,
}: {
  column: D1Column;
  disabled: boolean;
  draft: FieldDraft;
  fk: D1ForeignKey | undefined;
  onChange: (patch: Partial<FieldDraft>) => void;
  onOpenFk: (() => void) | null;
  original: D1Cell;
}) => {
  const value = draft.text;
  const date = draft.isNull ? null : parseTimestamp(value);
  const json = draft.isNull || disabled ? null : jsonValid(value);
  const showNow = !disabled && isTimestampColumn(column.name, column.type);

  return (
    <div class={x(ui.flexRow, ui.flexWrap, ui.itemsCenter, ui.gap2, ui.textXs, s.helpers)}>
      {showNow ? (
        <button
          type="button"
          class={button({ variant: "ghost", size: "sm" })}
          title="Set to now, in this field's existing format"
          onclick={() => {
            onChange({
              isNull: false,
              text: nowValue(timestampKind(original)),
              touched: true,
            });
          }}
        >
          Now
        </button>
      ) : null}
      {json === null ? null : (
        <button
          type="button"
          class={button({ variant: "ghost", size: "sm" })}
          onclick={() => {
            const pretty = formatJson(value);

            if (pretty !== null) {
              onChange({ text: pretty, touched: true });
            }
          }}
        >
          Format JSON
        </button>
      )}
      {json === false ? (
        <span class={x(ui.dangerText)}>invalid JSON</span>
      ) : null}
      {onOpenFk === null ? null : (
        <button
          type="button"
          class={button({ variant: "ghost", size: "sm" })}
          onclick={onOpenFk}
        >
          {`Open → ${fk?.table ?? ""}`}
        </button>
      )}
      {date === null ? null : (
        <span class={x(ui.mutedText)}>
          {formatDateTime(date)} · {timeAgo(date.getTime())}
        </span>
      )}
    </div>
  );
};

/** One editable field: legend, control and helpers. */
const FieldRow = ({
  column,
  dirty,
  disabled,
  draft,
  fk,
  inputId,
  note,
  onChange,
  onOpenFk,
  onToggleNull,
  original,
  pkBadge,
}: {
  column: D1Column;
  dirty: boolean;
  disabled: boolean;
  draft: FieldDraft;
  fk: D1ForeignKey | undefined;
  inputId: string;
  note: string | null;
  onChange: (patch: Partial<FieldDraft>) => void;
  onOpenFk: (() => void) | null;
  onToggleNull: (isNull: boolean) => void;
  /** The stored cell, so `Now` keeps the field's existing format. */
  original: D1Cell;
  pkBadge: string | null;
}) => (
  <fieldset class={x(ui.wFull, dirty ? s.fieldDirty : s.fieldClean)}>
    <FieldLegend
      column={column}
      disabled={disabled}
      draft={draft}
      fk={fk}
      inputId={inputId}
      note={note}
      onToggleNull={onToggleNull}
      pkBadge={pkBadge}
    />
    <FieldValue
      column={column}
      disabled={disabled}
      draft={draft}
      inputId={inputId}
      onChange={onChange}
    />
    <FieldHelpers
      column={column}
      disabled={disabled}
      draft={draft}
      fk={fk}
      onChange={onChange}
      onOpenFk={onOpenFk}
      original={original}
    />
  </fieldset>
);

export const RowEditor = ({
  binding,
  onClose,
  onOpenFk,
  onSaved,
  onToast,
  row,
  schema,
  slug,
}: {
  binding: string;
  onClose: () => void;
  onOpenFk: (target: { column: string; table: string; value: D1Cell }) => void;
  onSaved: () => void;
  onToast: (text: string) => void;
  /** The row being edited; null opens an INSERT. */
  row: Record<string, D1Cell> | null;
  schema: D1TableSchema;
  slug: string;
}) => {
  const isEdit = row !== null;
  const original = row ?? {};
  const busy = atom(false);
  const confirmingDelete = atom(false);
  const failure = atom("");
  const pending = atom<Pending | null>(null);
  const drafts = atom<FieldDrafts>(initialDrafts(schema.columns, row));
  const dialog = atom<HTMLDialogElement | null>(null);

  const keyForOriginal = (): D1Key => keyFor(schema.columns, original);

  const scope = {
    columns: schema.columns,
    drafts: drafts(),
    isEdit,
    locked: [] as readonly string[],
    original,
  };

  const values = writeValues(scope);
  const changeCount = Object.keys(values).length;
  const dirty = changeCount > 0;
  const pkCount = schema.columns.filter((column) => column.pk > 0).length;

  const patch = (name: string, next: Partial<FieldDraft>) => {
    const current = drafts();
    const existing = current[name] ?? draftFromCell(original[name] ?? null);
    drafts.set({ ...current, [name]: { ...existing, ...next } });
  };

  const save = async () => {
    if (busy() || !dirty) {
      return;
    }

    busy.set(true);

    try {
      const input: D1WriteInput = {
        slug,
        binding,
        table: schema.table,
        op: isEdit ? "update" : "insert",
        key: isEdit ? keyForOriginal() : {},
        values,
      };
      await d1run<D1WriteInput, { ok: true }>("d1_write", input);
      onToast(isEdit ? "Row updated" : "Row created");
      onSaved();
      onClose();
    } catch (error) {
      failure.set(error instanceof Error ? error.message : String(error));
    } finally {
      busy.set(false);
    }
  };

  const remove = async () => {
    if (busy()) {
      return;
    }

    busy.set(true);

    try {
      const input: D1WriteInput = {
        slug,
        binding,
        table: schema.table,
        op: "delete",
        key: keyForOriginal(),
        values: {},
      };
      await d1run<D1WriteInput, { ok: true }>("d1_write", input);
      onToast("Row deleted");
      onSaved();
      onClose();
    } catch (error) {
      failure.set(error instanceof Error ? error.message : String(error));
    } finally {
      busy.set(false);
    }
  };

  const requestClose = () => {
    pending.set(dirty ? { kind: "close" } : null);
    if (!dirty) {
      onClose();
    }
  };

  const openFk = (column: D1Column) => {
    const fk = schema.foreign_keys.find((key) => key.from === column.name);

    if (fk === undefined) {
      return;
    }

    const draft = drafts()[column.name] ?? draftFromCell(null);

    const target: Pending = {
      column: fk.to,
      kind: "fk",
      table: fk.table,
      value: cellFromDraft(draft),
    };

    if (dirty) {
      pending.set(target);
      return;
    }

    onOpenFk(target);
  };

  const keyLabel = (): string =>
    Object.entries(keyForOriginal())
      .map(([name, value]) => `${name} = ${value === null ? "NULL" : value}`)
      .join(", ");

  const titleId = `d1-editor-title-${schema.table}`;
  const activePending = pending();
  const title = isEdit ? "Update row" : "Insert row";

  return (
    <dialog
      class={`${sheetContent({ side: "right" })} ${x(s.editor)}`}
      aria-labelledby={titleId}
      ref={(el) => {
        const element = el as HTMLDialogElement | null;
        dialog.set(element);
        if (element && !element.open) {
          element.showModal();
          // Focus the first editable field (showModal focuses the close
          // button instead). One frame is enough: the box is mounted now.
          requestAnimationFrame(() => {
            const target =
              element.querySelector<HTMLElement>(FIELD_SELECTOR) ??
              element.querySelector<HTMLElement>("h3");
            target?.focus();
          });
        }
      }}
      onclose={() => {
        // Native Escape/backdrop close goes through the same discard guard.
        if (pending() === null && !dirty) {
          onClose();
        }
      }}
      onkeydown={(event) => {
        if ((event.ctrlKey || event.metaKey) && event.key === "Enter") {
          event.preventDefault();
          void save();
        }
      }}
    >
      <div class={x(s.sheet)}>
        <header class={x(ui.flexRow, ui.itemsCenter, ui.gap2, ui.px4, ui.py3, s.hairlineBottom)}>
          <h3
            id={titleId}
            tabindex="-1"
            class={x(ui.m0, ui.textLg, ui.fontSemibold, s.noOutline)}
          >
            {title}
            <span class={x(ui.fontNormal, ui.mutedText)}> · {schema.table}</span>
          </h3>
          <button
            type="button"
            class={`${button({ variant: "ghost", size: "iconSm" })} ${x(ui.mlAuto)}`}
            aria-label="Close editor"
            onclick={requestClose}
          >
            <CloseIcon />
          </button>
        </header>
        <div class={x(ui.flexCol, ui.minH0, ui.flex1, ui.gap2, ui.px4, ui.py3, s.scrollY)}>
          {activePending === null ? null : (
            <div class={alert()} role="alert">
              <span>
                {activePending.kind === "close"
                  ? `You have ${changeCount} unsaved change${changeCount === 1 ? "" : "s"}.`
                  : "This field links elsewhere — leave without saving?"}
              </span>
              <button
                type="button"
                class={button({ size: "sm" })}
                onclick={() => {
                  pending.set(null);
                  if (activePending.kind === "close") {
                    dialog()?.close();
                    onClose();
                  } else {
                    onOpenFk(activePending);
                  }
                }}
              >
                Discard
              </button>
              <button
                type="button"
                class={button({ variant: "ghost", size: "sm" })}
                onclick={() => {
                  pending.set(null);
                }}
              >
                Keep editing
              </button>
            </div>
          )}
          {failure() === "" ? null : (
            <p class={x(ui.m0, ui.dangerText, ui.textSm)}>{failure()}</p>
          )}
          {schema.columns.map((column) => {
            const draft =
              drafts()[column.name] ??
              draftFromCell(original[column.name] ?? null);

            const fk = schema.foreign_keys.find(
              (key) => key.from === column.name,
            );

            const cell = original[column.name] ?? null;
            const note =
              cell !== null && isBlobText(cell) ? "binary" : null;

            return (
              <FieldRow
                key={column.name}
                column={column}
                dirty={
                  isEdit
                    ? draftDiffers(draft, cell)
                    : draft.touched
                }
                disabled={note !== null || (isEdit && column.pk > 0)}
                draft={draft}
                fk={fk}
                inputId={`d1-field-${schema.table}-${column.name}`}
                note={note}
                onChange={(next) => {
                  patch(column.name, next);
                }}
                onOpenFk={
                  fk === undefined
                    ? null
                    : () => {
                        openFk(column);
                      }
                }
                onToggleNull={(isNull) => {
                  patch(column.name, { isNull, touched: true });
                }}
                original={cell}
                pkBadge={pkBadgeFor(column, pkCount)}
              />
            );
          })}
        </div>
        <footer class={x(ui.flexRow, ui.flexWrap, ui.itemsCenter, ui.gap2, ui.px4, ui.py3, s.hairlineTop)}>
          {isEdit ? (
            confirmingDelete() ? (
              <span class={x(ui.flexRow, ui.flexWrap, ui.itemsCenter, ui.gap2, ui.textSm)}>
                <span class={x(ui.dangerText)}>Delete row where {keyLabel()}?</span>
                <button
                  type="button"
                  class={button({
                    variant: "destructive",
                    size: "sm",
                    disabled: busy(),
                  })}
                  disabled={busy()}
                  onclick={() => {
                    void remove();
                  }}
                >
                  {busy() ? "Deleting…" : "Delete"}
                </button>
                <button
                  type="button"
                  class={button({
                    variant: "ghost",
                    size: "sm",
                    disabled: busy(),
                  })}
                  disabled={busy()}
                  onclick={() => {
                    confirmingDelete.set(false);
                  }}
                >
                  Cancel
                </button>
              </span>
            ) : (
              <button
                type="button"
                class={`${button({ variant: "ghost", size: "sm" })} ${x(ui.dangerText)}`}
                onclick={() => {
                  confirmingDelete.set(true);
                }}
              >
                Delete row
              </button>
            )
          ) : null}
          <span class={x(ui.mlAuto, ui.textXs, ui.mutedText)}>
            {dirty
              ? `${changeCount} change${changeCount === 1 ? "" : "s"}`
              : isEdit
                ? "No changes"
                : "Untouched fields use their DDL default"}
          </span>
          <button
            type="button"
            class={button({ variant: "ghost", size: "sm", disabled: busy() })}
            disabled={busy()}
            onclick={requestClose}
          >
            Cancel
          </button>
          <button
            type="button"
            class={button({ size: "sm", disabled: busy() || !dirty })}
            disabled={busy() || !dirty}
            onclick={() => {
              void save();
            }}
          >
            {busy() ? "Saving…" : "Save"}
          </button>
        </footer>
      </div>
      <form method="dialog">
        <button class={sheetBackdrop()} aria-label="Close dialog">close</button>
      </form>
    </dialog>
  );
};
