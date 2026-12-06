// The D1 data grid: a sticky header with sortable columns, a selection
// column with a bulk-delete bar, truncated cells (see ./cells) and the
// pager footer. Rows come from the server for exactly the URL query handed
// in, so this component is mounted per query (`key` in ./panel). Ported
// from Noite's `lib/storage/d1/grid.tsx` (noite@58a977a); reads and the
// bulk delete run through the registered `d1_rows` / `d1_delete_rows`
// actions, and the Noite-only row actions and capability gates are gone.

import * as stylex from "@stylexjs/stylex";
import { atom } from "ilha";
import type { View } from "ilha";
import { Checkbox, CheckboxIndicator } from "@ilha/ui-sdk/checkbox";
import { button } from "coatx/button";
import { checkbox, checkboxIndicator } from "coatx/checkbox";
import { input } from "coatx/input";
import { nativeSelect } from "coatx/native-select";
import {
  table,
  tableBody,
  tableCell,
  tableContainer,
  tableHead,
  tableHeader,
  tableRow,
} from "coatx/table";
import { colors } from "coatx/tokens.stylex";

import { d1run } from "../../actions/data-d1.ts";
import type { D1DeleteRowsInput } from "../../actions/data-d1.ts";
import {
  CheckIcon,
  ChevronLeftIcon,
  ChevronRightIcon,
  KeyIcon,
} from "../../icons.tsx";
import { ui, x } from "../../ui.stylex.ts";
import { isTimestampColumn, keyFor } from "./d1-values.ts";
import type {
  D1Cell,
  D1Rows,
  D1RowsQuery,
  D1TableSchema,
} from "./types.ts";
import { CellValue } from "./cells.tsx";
import { DEFAULT_PAGE_SIZE, PAGE_SIZES, pageCount } from "./state.ts";

const s = stylex.create({
  pagerInput: {
    width: "4rem",
    textAlign: "center",
  },
  bulkBar: {
    backgroundColor: colors.muted,
  },
  // The header row pins while the grid scrolls (daisy's table-pin-rows).
  stick: {
    position: "sticky",
    top: 0,
    zIndex: 10,
    backgroundColor: colors.card,
  },
  selectCol: {
    width: "2.5rem",
  },
  // A header cell is a button reset: it sorts, so it reads as one control.
  thButton: {
    appearance: "none",
    backgroundColor: "transparent",
    borderWidth: 0,
    color: "inherit",
    cursor: "pointer",
    display: "inline-flex",
    alignItems: "center",
    font: "inherit",
    fontWeight: 600,
    gap: "0.25rem",
    margin: 0,
    padding: 0,
  },
  typeLabel: {
    fontSize: "0.75rem",
    lineHeight: "1rem",
    fontWeight: 400,
    opacity: 0.5,
  },
  middle: {
    verticalAlign: "middle",
  },
  clickable: {
    cursor: "pointer",
  },
  footer: {
    borderTopWidth: "1px",
    borderTopStyle: "solid",
    borderTopColor: colors.border,
  },
});

const Pager = ({
  onPage,
  onSize,
  page,
  pageSize,
  total,
}: {
  onPage: (page: number) => void;
  onSize: (size: number) => void;
  page: number;
  pageSize: number;
  total: number;
}) => {
  const pages = pageCount(total, pageSize);

  return (
    <div class={x(ui.flexRow, ui.flexWrap, ui.itemsCenter, ui.gap2, ui.textSm)}>
      <label class={x(ui.flexRow, ui.itemsCenter, ui.gap1)}>
        <span class={x(ui.mutedText)}>Page</span>
        <input
          class={`${input({ size: "sm" })} ${x(s.pagerInput)}`}
          type="number"
          min="1"
          max={pages}
          aria-label="Page"
          value={String(page + 1)}
          onchange={(event) => {
            const next = Math.trunc(Number(event.currentTarget.value)) || 1;
            onPage(Math.min(Math.max(next - 1, 0), pages - 1));
          }}
        />
        <span class={x(ui.mutedText)}>of {pages}</span>
      </label>
      <button
        type="button"
        class={button({ variant: "ghost", size: "iconSm" })}
        aria-label="Previous page"
        disabled={page === 0}
        onclick={() => {
          onPage(Math.max(page - 1, 0));
        }}
      >
        <ChevronLeftIcon />
      </button>
      <button
        type="button"
        class={button({ variant: "ghost", size: "iconSm" })}
        aria-label="Next page"
        disabled={page + 1 >= pages}
        onclick={() => {
          onPage(Math.min(page + 1, pages - 1));
        }}
      >
        <ChevronRightIcon />
      </button>
      <label class={x(ui.flexRow, ui.itemsCenter, ui.gap1)}>
        <span class={x(ui.srOnly)}>Rows per page</span>
        <select
          class={nativeSelect({ size: "sm" })}
          aria-label="Rows per page"
          onchange={(event) => {
            onSize(Number(event.currentTarget.value) || DEFAULT_PAGE_SIZE);
          }}
        >
          {PAGE_SIZES.map((size) => (
            <option key={size} value={size} selected={size === pageSize}>
              {size} / page
            </option>
          ))}
        </select>
      </label>
      <span class={x(ui.mutedText)}>
        {total} record{total === 1 ? "" : "s"}
      </span>
    </div>
  );
};

export const RowsGrid = ({
  binding,
  canWrite,
  data,
  onChanged,
  onOpenRow,
  onPage,
  onSize,
  onSort,
  onToast,
  query,
  schema,
  slug,
  viewSlot,
}: {
  binding: string;
  /** False for collaborators: rows render read-only, no selection. */
  canWrite: boolean;
  /** The panel fetches rows in parallel with the schema and hands them in. */
  data: D1Rows;
  onChanged: () => void;
  onOpenRow: (row: Record<string, D1Cell>) => void;
  onPage: (page: number) => void;
  onSize: (size: number) => void;
  onSort: (column: string) => void;
  onToast: (text: string) => void;
  query: D1RowsQuery;
  schema: D1TableSchema;
  slug: string;
  viewSlot: View;
}) => {
  const selected = atom<Record<string, true>>({});
  const confirming = atom(false);
  const busy = atom(false);
  const failure = atom("");

  const schemaColumn = (name: string) =>
    schema.columns.find((column) => column.name === name);

  const selectedIndexes = Object.keys(selected());
  const allSelected =
    data.rows.length > 0 && selectedIndexes.length === data.rows.length;

  const bulkDelete = async () => {
    if (busy()) {
      return;
    }

    busy.set(true);

    try {
      const keys = selectedIndexes.map((index) => {
        const record: Record<string, D1Cell> = {};
        for (const [position, name] of data.columns.entries()) {
          record[name] = data.rows[Number(index)]?.[position] ?? null;
        }
        return keyFor(schema.columns, record);
      });

      const input: D1DeleteRowsInput = { slug, binding, table: data.table, keys };
      const result = await d1run<D1DeleteRowsInput, { deleted: number }>(
        "d1_delete_rows",
        input,
      );

      failure.set("");
      selected.set({});
      confirming.set(false);
      onToast(
        `${result.deleted} row${result.deleted === 1 ? "" : "s"} deleted`,
      );
      onChanged();
    } catch (error) {
      failure.set(error instanceof Error ? error.message : String(error));
    } finally {
      busy.set(false);
    }
  };

  return (
    <div class={x(ui.flexCol, ui.minH0, ui.flex1)}>
      {selectedIndexes.length > 0 ? (
        <div
          class={x(
            ui.flexRow,
            ui.itemsCenter,
            ui.gap2,
            ui.px3,
            ui.py15,
            ui.textSm,
            s.bulkBar,
          )}
        >
          <span class={x(ui.fontMedium)}>{selectedIndexes.length} selected</span>
          {confirming() ? (
            <>
              <span class={x(ui.dangerText)}>
                Delete {selectedIndexes.length} row(s)? This cannot be undone.
              </span>
              <button
                type="button"
                class={button({
                  variant: "destructive",
                  size: "sm",
                  disabled: busy(),
                })}
                disabled={busy()}
                onclick={() => {
                  void bulkDelete();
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
                  confirming.set(false);
                }}
              >
                Cancel
              </button>
            </>
          ) : (
            <button
              type="button"
              class={button({ variant: "ghost", size: "sm" })}
              onclick={() => {
                confirming.set(true);
              }}
            >
              Delete
            </button>
          )}
          <button
            type="button"
            class={`${button({ variant: "ghost", size: "sm" })} ${x(ui.mlAuto)}`}
            onclick={() => {
              selected.set({});
            }}
          >
            Clear
          </button>
        </div>
      ) : null}
      {failure() ? (
        <p class={x(ui.m0, ui.dangerText, ui.px3, ui.py1, ui.textSm)}>
          {failure()}
        </p>
      ) : null}
      <div class={x(ui.minH0, ui.flex1, ui.overflowAuto)}>
        {data.rows.length === 0 ? (
          <p class={x(ui.m0, ui.p4, ui.textSm, ui.mutedText)}>
            {data.total === 0
              ? "This table has no rows."
              : "No rows match the current filters."}
          </p>
        ) : (
          <div class={tableContainer()}>
            <table class={table()}>
              <thead class={`${tableHeader()} ${x(s.stick)}`}>
                <tr class={tableRow()}>
                  {canWrite ? (
                    <th class={`${tableHead()} ${x(s.selectCol)}`}>
                      <Checkbox
                        aria-label="Select all rows on this page"
                        checked={allSelected}
                        onCheckedChange={() => {
                          if (allSelected) {
                            selected.set({});
                            return;
                          }

                          const next: Record<string, true> = {};
                          for (const [index] of data.rows.entries()) {
                            next[String(index)] = true;
                          }
                          selected.set(next);
                        }}
                        class={(state) =>
                          checkbox({ checked: state.checked })
                        }
                      >
                        <CheckboxIndicator
                          keepMounted
                          class={(state) =>
                            checkboxIndicator({ checked: state.checked })
                          }
                        >
                          <CheckIcon size={12} />
                        </CheckboxIndicator>
                      </Checkbox>
                    </th>
                  ) : null}
                  {data.columns.map((name) => {
                    const column = schemaColumn(name);
                    const sort = query.sort;
                    const mark =
                      sort === null || sort.column !== name
                        ? null
                        : sort.desc
                          ? "▼"
                          : "▲";

                    return (
                      <th key={name} class={tableHead()}>
                        <button
                          type="button"
                          class={x(s.thButton, ui.whitespaceNowrap)}
                          title={`Sort by ${name}`}
                          onclick={() => {
                            onSort(name);
                          }}
                        >
                          {column !== undefined && column.pk > 0 ? (
                            <KeyIcon />
                          ) : null}
                          {name}
                          <span class={x(s.typeLabel)}>
                            {column?.type ?? ""}
                          </span>
                          {mark === null ? null : (
                            <span aria-hidden="true">{mark}</span>
                          )}
                        </button>
                      </th>
                    );
                  })}
                </tr>
              </thead>
              <tbody class={tableBody()}>
                {data.rows.map((cells, index) => {
                  const record: Record<string, D1Cell> = {};
                  for (const [position, name] of data.columns.entries()) {
                    record[name] = cells[position] ?? null;
                  }

                  return (
                    <tr
                      key={String(index)}
                      class={canWrite ? `${tableRow()} ${x(s.clickable)}` : tableRow()}
                      onclick={
                        canWrite
                          ? () => {
                              onOpenRow(record);
                            }
                          : undefined
                      }
                    >
                      {canWrite ? (
                        <td
                          class={tableCell()}
                          onclick={(event) => {
                            event.stopPropagation();
                          }}
                        >
                          <Checkbox
                            aria-label={`Select row ${index + 1}`}
                            checked={selected()[String(index)] === true}
                            onCheckedChange={(next) => {
                              const current: Record<string, true> = {};
                              for (const [key] of Object.entries(selected())) {
                                if (key !== String(index)) {
                                  current[key] = true;
                                }
                              }
                              if (next === true) {
                                current[String(index)] = true;
                              }
                              selected.set(current);
                            }}
                            class={(state) =>
                              checkbox({ checked: state.checked })
                            }
                          >
                            <CheckboxIndicator
                              keepMounted
                              class={(state) =>
                                checkboxIndicator({ checked: state.checked })
                              }
                            >
                              <CheckIcon size={12} />
                            </CheckboxIndicator>
                          </Checkbox>
                        </td>
                      ) : null}
                      {data.columns.map((name, columnIndex) => {
                        const column = schemaColumn(name);

                        return (
                          <td key={name} class={`${tableCell()} ${x(s.middle)}`}>
                            <CellValue
                              cell={cells[columnIndex] ?? null}
                              columnName={name}
                              columnType={column?.type ?? ""}
                              timestamp={isTimestampColumn(
                                name,
                                column?.type ?? "",
                              )}
                            />
                          </td>
                        );
                      })}
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        )}
      </div>
      <div
        class={x(
          ui.flexRow,
          ui.flexWrap,
          ui.itemsCenter,
          ui.justifyBetween,
          ui.gap2,
          ui.px3,
          ui.py2,
          s.footer,
        )}
      >
        <Pager
          onPage={onPage}
          onSize={onSize}
          page={data.page}
          pageSize={data.page_size}
          total={data.total}
        />
        {viewSlot}
      </div>
    </div>
  );
};
