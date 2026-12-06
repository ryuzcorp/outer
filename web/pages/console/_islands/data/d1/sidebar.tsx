// The D1 editor's left rail: database identity, a table filter and the
// table list with row counts. Collapses to a `<select>` on small screens.
// Ported from Noite's `lib/storage/d1/sidebar.tsx` (noite@58a977a); the
// read-only lock and the app back-link are gone (owner-only console; the
// console sidebar already names the app).

import * as stylex from "@stylexjs/stylex";
import { atom } from "ilha";
import { badge } from "coatx/badge";
import { input, inputAddon, inputGroup } from "coatx/input";
import { nativeSelect } from "coatx/native-select";
import {
  sidebar,
  sidebarContent,
  sidebarFooter,
  sidebarHeader,
  sidebarMenu,
  sidebarMenuBadge,
  sidebarMenuButton,
  sidebarMenuItem,
} from "coatx/sidebar";
import { colors } from "coatx/tokens.stylex";

import { SearchIcon } from "../../icons.tsx";
import { ui, x } from "../../ui.stylex.ts";
import type { D1TableInfo } from "./types.ts";

const s = stylex.create({
  // The rail only exists at tablet widths and up; the select below covers
  // small screens.
  rail: {
    display: "none",
    "@media (min-width: 48rem)": {
      display: "flex",
    },
  },
  mobile: {
    borderBottomWidth: "1px",
    borderBottomStyle: "solid",
    borderBottomColor: colors.border,
    "@media (min-width: 48rem)": {
      display: "none",
    },
  },
  footer: {
    borderTopWidth: "1px",
    borderTopStyle: "solid",
    borderTopColor: colors.border,
    color: colors.mutedForeground,
    fontSize: "0.75rem",
    lineHeight: "1rem",
    paddingBlock: "0.5rem",
    paddingInline: "0.75rem",
  },
});

export const TableSidebar = ({
  binding,
  current,
  onSelect,
  tables,
}: {
  binding: string;
  current: string;
  onSelect: (table: string) => void;
  tables: D1TableInfo[];
}) => {
  const query = atom("");

  const needle = query().trim().toLowerCase();
  const visible =
    needle === ""
      ? tables
      : tables.filter((table) => table.name.toLowerCase().includes(needle));

  return (
    <aside class={`${sidebar()} ${x(s.rail)}`} aria-label="Tables">
      <div class={sidebarHeader()}>
        <div class={x(ui.flexRow, ui.itemsCenter, ui.gap2)}>
          <span class={x(ui.truncate, ui.fontSemibold)} title={binding}>
            {binding}
          </span>
          <span class={badge()}>D1</span>
        </div>
      </div>
      <div class={sidebarContent()}>
        <label class={inputGroup()}>
          <span class={inputAddon()}>
            <SearchIcon size={16} />
          </span>
          <input
            type="search"
            class={input({ size: "sm" })}
            aria-label="Search tables"
            placeholder="Search tables"
            value={query()}
            oninput={(event) => {
              query.set(event.currentTarget.value);
            }}
          />
        </label>
        <nav aria-label="Tables">
          <ul class={sidebarMenu()}>
            {visible.map((table) => (
              <li key={table.name} class={sidebarMenuItem()}>
                <button
                  type="button"
                  class={sidebarMenuButton({
                    active: table.name === current,
                  })}
                  aria-current={table.name === current ? "true" : undefined}
                  onclick={() => {
                    onSelect(table.name);
                  }}
                >
                  <span class={x(ui.minW0, ui.flex1, ui.truncate, ui.textLeft)}>
                    {table.name}
                  </span>
                  <span class={`${sidebarMenuBadge()} ${x(ui.tabularNums)}`}>
                    {table.row_count}
                  </span>
                </button>
              </li>
            ))}
          </ul>
          {visible.length === 0 ? (
            <p class={x(ui.textSm, ui.mutedText, ui.px3, ui.py1)}>
              No tables match.
            </p>
          ) : null}
        </nav>
      </div>
      <div class={`${sidebarFooter()} ${x(s.footer)}`}>
        {tables.length} table{tables.length === 1 ? "" : "s"}
      </div>
    </aside>
  );
};

/** The sidebar's mobile stand-in: one select above the grid. */
export const TableSelect = ({
  binding,
  current,
  onSelect,
  tables,
}: {
  binding: string;
  current: string;
  onSelect: (table: string) => void;
  tables: D1TableInfo[];
}) => (
  <div class={x(ui.flexRow, ui.flexWrap, ui.itemsCenter, ui.gap2, ui.px3, ui.py2, s.mobile)}>
    <span class={x(ui.truncate, ui.textSm, ui.fontSemibold)}>{binding}</span>
    <span class={badge()}>D1</span>
    <label class={x(ui.flexRow, ui.itemsCenter, ui.gap2, ui.textSm, ui.mlAuto)}>
      <span class={x(ui.srOnly)}>Table</span>
      <select
        class={nativeSelect({ size: "sm" })}
        aria-label="Table"
        onchange={(event) => {
          onSelect(event.currentTarget.value);
        }}
      >
        {tables.map((table) => (
          <option
            key={table.name}
            value={table.name}
            selected={table.name === current}
          >
            {table.name} ({table.row_count === 1 ? "1 row" : `${table.row_count} rows`})
          </option>
        ))}
      </select>
    </label>
  </div>
);
