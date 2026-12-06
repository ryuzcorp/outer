// The D1 editor toolbar: server-side row search, a filter popover, sort,
// refresh and Insert. All state it shows comes from the URL query; applying
// a control writes those params (see ./state). Ported from Noite's
// `lib/storage/d1/toolbar.tsx` (noite@58a977a); the insert capability gate
// is gone (owner-only console).

import * as stylex from "@stylexjs/stylex";
import { atom } from "ilha";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
import { input, inputAddon, inputGroup } from "coatx/input";
import { nativeSelect } from "coatx/native-select";
import { popoverContent } from "coatx/popover";
import {
  SegmentedControl,
  SegmentedControlItem,
} from "@ilha/ui-sdk/segmented-control";
import { segmentedControl, segmentedControlItem } from "coatx/segmented-control";
import { colors } from "coatx/tokens.stylex";

import {
  CloseIcon,
  FilterIcon,
  PlusIcon,
  RefreshIcon,
  SearchIcon,
  SortIcon,
} from "../../icons.tsx";
import { onPopoverToggle, syncPopoverSummary } from "../../popover.ts";
import { ui, x } from "../../ui.stylex.ts";
import type { D1Column, D1Filter, D1FilterOp, D1RowsQuery } from "./types.ts";
import {
  FILTER_OP_LABELS,
  FILTER_OPS,
  MAX_FILTERS,
  encodeFilters,
  encodeSort,
} from "./state.ts";

const s = stylex.create({
  bar: {
    borderBottomWidth: "1px",
    borderBottomStyle: "solid",
    borderBottomColor: colors.border,
  },
  search: {
    width: "14rem",
    maxWidth: "100%",
  },
  // The popovers stay native `<details data-popover>` (the stack's
  // preferred pattern, see web/pages/console/STATE.md): only the panel is
  // coatx. It anchors under the trigger on wide screens and pins to the
  // viewport gutters on small ones.
  popoverAnchor: {
    position: "relative",
  },
  menu: {
    position: "absolute",
    top: "calc(100% + 0.25rem)",
    left: 0,
    zIndex: 50,
    width: "30rem",
    maxWidth: "92vw",
    "@media (max-width: 47.99rem)": {
      left: "0.5rem",
      right: "0.5rem",
      width: "auto",
    },
  },
  menuNarrow: {
    position: "absolute",
    top: "calc(100% + 0.25rem)",
    left: 0,
    zIndex: 50,
    width: "18rem",
    maxWidth: "92vw",
    "@media (max-width: 47.99rem)": {
      left: "0.5rem",
      right: "0.5rem",
      width: "auto",
    },
  },
  inlineFromSm: {
    display: "none",
    "@media (min-width: 40rem)": {
      display: "inline",
    },
  },
  rowField: {
    flexGrow: 1,
    flexShrink: 1,
    flexBasis: "8rem",
    minWidth: "8rem",
  },
  valueField: {
    flexGrow: 1,
    flexShrink: 1,
    flexBasis: "6rem",
    minWidth: "6rem",
  },
  footer: {
    borderTopWidth: "1px",
    borderTopStyle: "solid",
    borderTopColor: colors.border,
    marginTop: "0.75rem",
    paddingTop: "0.75rem",
  },
});

const closePopover = (id: string) => {
  const details = document.getElementById(id);
  // Runtime-checked: only a `<details>` popover has this id.
  if (details instanceof HTMLDetailsElement) {
    details.removeAttribute("open");
    syncPopoverSummary(details);
  }
};

const FilterPopover = ({
  applied,
  columns,
  onApply,
}: {
  applied: D1Filter[];
  columns: D1Column[];
  onApply: (filters: D1Filter[]) => void;
}) => {
  const rows = atom<D1Filter[]>(applied);

  return (
    <details
      class={x(s.popoverAnchor)}
      id="d1-filter-popover"
      data-popover
      ontoggle={(e: Event) => onPopoverToggle(e)}
    >
      <summary
        class={button({ variant: "ghost", size: "sm" })}
        aria-label="Filter rows"
        aria-expanded="false"
        aria-controls="d1-filter-menu"
        title="Filter rows"
      >
        <FilterIcon />
        <span class={x(s.inlineFromSm)}>Filter</span>
        {applied.length > 0 ? (
          <span class={badge()}>{applied.length}</span>
        ) : null}
      </summary>
      <div
        id="d1-filter-menu"
        class={`${popoverContent()} ${x(s.menu)}`}
      >
        <div class={x(ui.flexCol, ui.gap2)}>
          {rows().map((row, index) => (
            <div
              class={x(ui.flexRow, ui.flexWrap, ui.itemsCenter, ui.gap1)}
              key={`${index}:${row.column}`}
            >
              <select
                class={`${nativeSelect({ size: "sm" })} ${x(s.rowField)}`}
                aria-label="Filter column"
                value={row.column}
                onchange={(event) => {
                  const next = rows().map((candidate, i) =>
                    i === index
                      ? { ...candidate, column: event.currentTarget.value }
                      : candidate,
                  );
                  rows.set(next);
                }}
              >
                {columns.map((column) => (
                  <option
                    key={column.name}
                    value={column.name}
                    selected={column.name === row.column}
                  >
                    {column.name}
                  </option>
                ))}
              </select>
              <select
                class={nativeSelect({ size: "sm" })}
                aria-label="Operator"
                value={row.op ?? "eq"}
                onchange={(event) => {
                  // SAFETY: the options are exactly FILTER_OPS.
                  const op = event.currentTarget.value as D1FilterOp;
                  const next = rows().map((candidate, i) =>
                    i === index ? { ...candidate, op } : candidate,
                  );
                  rows.set(next);
                }}
              >
                {FILTER_OPS.map((candidate) => (
                  <option
                    key={candidate}
                    value={candidate}
                    selected={candidate === (row.op ?? "eq")}
                  >
                    {FILTER_OP_LABELS[candidate]}
                  </option>
                ))}
              </select>
              <input
                class={`${input({ size: "sm" })} ${x(s.valueField)}`}
                type="text"
                aria-label="Filter value"
                placeholder="value"
                disabled={row.op === "is_null" || row.op === "not_null"}
                value={row.value}
                oninput={(event) => {
                  const next = rows().map((candidate, i) =>
                    i === index
                      ? { ...candidate, value: event.currentTarget.value }
                      : candidate,
                  );
                  rows.set(next);
                }}
              />
              <button
                type="button"
                class={button({ variant: "ghost", size: "iconSm" })}
                aria-label="Remove filter"
                onclick={() => {
                  rows.set(rows().filter((_row, i) => i !== index));
                }}
              >
                <CloseIcon />
              </button>
            </div>
          ))}
          {rows().length === 0 ? (
            <p class={x(ui.m0, ui.textSm, ui.mutedText)}>
              No filters — every row shows.
            </p>
          ) : null}
        </div>
        <div
          class={x(
            ui.flexRow,
            ui.itemsCenter,
            ui.justifyBetween,
            s.footer,
          )}
        >
          <button
            type="button"
            class={button({
              variant: "ghost",
              size: "sm",
              disabled: applied.length === 0,
            })}
            disabled={applied.length === 0}
            onclick={() => {
              rows.set([]);
              onApply([]);
              closePopover("d1-filter-popover");
            }}
          >
            Clear
          </button>
          <div class={x(ui.flexRow, ui.itemsCenter, ui.gap2)}>
            <button
              type="button"
              class={button({
                variant: "ghost",
                size: "sm",
                disabled: rows().length >= MAX_FILTERS || columns.length === 0,
              })}
              disabled={rows().length >= MAX_FILTERS || columns.length === 0}
              onclick={() => {
                rows.set([
                  ...rows(),
                  { column: columns[0]?.name ?? "", op: "eq", value: "" },
                ]);
              }}
            >
              <PlusIcon />
              Add
            </button>
            <button
              type="button"
              class={button({ size: "sm" })}
              onclick={() => {
                onApply(rows());
                closePopover("d1-filter-popover");
              }}
            >
              Apply
            </button>
          </div>
        </div>
      </div>
    </details>
  );
};

const SortPopover = ({
  applied,
  columns,
  onApply,
}: {
  applied: D1RowsQuery["sort"];
  columns: D1Column[];
  onApply: (sort: D1RowsQuery["sort"]) => void;
}) => {
  const column = atom(applied?.column ?? columns[0]?.name ?? "");
  const desc = atom(applied?.desc ?? false);

  return (
    <details
      class={x(s.popoverAnchor)}
      id="d1-sort-popover"
      data-popover
      ontoggle={(e: Event) => onPopoverToggle(e)}
    >
      <summary
        class={button({ variant: "ghost", size: "sm" })}
        aria-label="Sort rows"
        aria-expanded="false"
        aria-controls="d1-sort-menu"
        title="Sort rows"
      >
        <SortIcon />
        <span class={x(s.inlineFromSm)}>Sort</span>
        {applied ? (
          <span class={x(s.inlineFromSm, ui.textXs, ui.mutedText)}>
            {applied.column} {applied.desc ? "↓" : "↑"}
          </span>
        ) : null}
      </summary>
      <div id="d1-sort-menu" class={`${popoverContent()} ${x(s.menuNarrow)}`}>
        <label class={x(ui.flexCol, ui.gap1, ui.textSm)}>
          Column
          <select
            class={nativeSelect({ size: "sm" })}
            value={column()}
            onchange={(event) => {
              column.set(event.currentTarget.value);
            }}
          >
            {columns.map((candidate) => (
              <option
                key={candidate.name}
                value={candidate.name}
                selected={candidate.name === column()}
              >
                {candidate.name}
              </option>
            ))}
          </select>
        </label>
        <SegmentedControl
          aria-label="Direction"
          value={desc() ? "desc" : "asc"}
          onValueChange={(next) => {
            if (next === "desc") {
              desc.set(true);
            } else if (next === "asc") {
              desc.set(false);
            }
          }}
          class={`${segmentedControl({ fullWidth: true })} ${x(ui.wFull)}`}
        >
          <SegmentedControlItem
            value="asc"
            aria-pressed={desc() ? "false" : "true"}
            class={(state) =>
              segmentedControlItem({ checked: state.checked })
            }
          >
            Ascending
          </SegmentedControlItem>
          <SegmentedControlItem
            value="desc"
            aria-pressed={desc() ? "true" : "false"}
            class={(state) =>
              segmentedControlItem({ checked: state.checked })
            }
          >
            Descending
          </SegmentedControlItem>
        </SegmentedControl>
        <div class={x(ui.flexRow, ui.justifyBetween)}>
          <button
            type="button"
            class={button({
              variant: "ghost",
              size: "sm",
              disabled: applied === null,
            })}
            disabled={applied === null}
            onclick={() => {
              onApply(null);
              closePopover("d1-sort-popover");
            }}
          >
            Clear
          </button>
          <button
            type="button"
            class={button({
              size: "sm",
              disabled: columns.length === 0,
            })}
            disabled={columns.length === 0}
            onclick={() => {
              onApply({ column: column(), desc: desc() });
              closePopover("d1-sort-popover");
            }}
          >
            Apply
          </button>
        </div>
      </div>
    </details>
  );
};

export const TableToolbar = ({
  applied,
  canWrite,
  columns,
  onApplyFilters,
  onApplySort,
  onInsert,
  onRefresh,
  onSearch,
}: {
  applied: D1RowsQuery;
  /** False for collaborators: reads stay, the Insert button hides. */
  canWrite: boolean;
  /** Columns the table can be filtered/sorted on. */
  columns: D1Column[];
  onApplyFilters: (filters: D1Filter[]) => void;
  onApplySort: (sort: D1RowsQuery["sort"]) => void;
  onInsert: () => void;
  onRefresh: () => void;
  onSearch: (needle: string) => void;
}) => {
  const typed = atom(applied.search);
  const timer = atom(0);

  return (
    <div
      class={x(
        ui.flexRow,
        ui.flexWrap,
        ui.itemsCenter,
        ui.gap2,
        ui.px3,
        ui.py2,
        s.bar,
      )}
    >
      <label class={`${inputGroup()} ${x(s.search)}`}>
        <span class={inputAddon()}>
          <SearchIcon size={16} />
        </span>
        <input
          type="search"
          class={input({ size: "sm" })}
          aria-label="Search rows"
          placeholder="Search rows…"
          value={typed()}
          oninput={(event) => {
            const { value } = event.currentTarget;
            typed.set(value);
            // Debounce: every commit changes the rows query, and a request
            // per keystroke would remount the grid each time.
            window.clearTimeout(timer());
            timer.set(
              window.setTimeout(() => {
                onSearch(value);
              }, 300),
            );
          }}
        />
      </label>
      <FilterPopover
        key={`filters:${encodeFilters(applied.filters)}`}
        applied={applied.filters}
        columns={columns}
        onApply={onApplyFilters}
      />
      <SortPopover
        key={`sort:${encodeSort(applied.sort)}`}
        applied={applied.sort}
        columns={columns}
        onApply={onApplySort}
      />
      <button
        type="button"
        class={button({ variant: "ghost", size: "iconSm" })}
        aria-label="Refresh rows"
        title="Refresh"
        onclick={() => {
          onRefresh();
        }}
      >
        <RefreshIcon />
      </button>
      {canWrite ? (
        <div class={x(ui.flexRow, ui.itemsCenter, ui.gap2, ui.mlAuto)}>
          <button
            type="button"
            class={button({ size: "sm" })}
            title="Insert a row"
            onclick={() => {
              onInsert();
            }}
          >
            <PlusIcon />
            Insert
          </button>
        </div>
      ) : null}
    </div>
  );
};
