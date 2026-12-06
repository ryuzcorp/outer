// The Definition view: the table's columns, indexes and foreign keys from
// the CREATE statement. Ported from Noite's `lib/storage/d1/definition.tsx`
// (noite@58a977a); the policy-lock badges are gone (owner-only console).

import * as stylex from "@stylexjs/stylex";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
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

import { CopyButton } from "../../common.tsx";
import { ui, x } from "../../ui.stylex.ts";
import type { D1TableSchema } from "./types.ts";

const s = stylex.create({
  pre: {
    backgroundColor: colors.muted,
    borderRadius: "0.5rem",
    margin: 0,
    overflowX: "auto",
    padding: "0.75rem",
  },
  preWrap: {
    position: "relative",
  },
  copyCorner: {
    position: "absolute",
    top: "0.5rem",
    right: "0.5rem",
  },
});

export const TableDefinition = ({ schema }: { schema: D1TableSchema }) => (
  <div class={x(ui.flexCol, ui.minH0, ui.flex1, ui.gap4, ui.overflowAuto, ui.p4)}>
    <section class={x(ui.flexCol, ui.gap2)}>
      <h2 class={x(ui.m0, ui.textSm, ui.fontSemibold, ui.mutedText)}>
        Columns
      </h2>
      <div class={tableContainer()}>
        <table class={table()}>
          <thead class={tableHeader()}>
            <tr class={tableRow()}>
              <th class={tableHead()}>Name</th>
              <th class={tableHead()}>Type</th>
              <th class={tableHead()}>Nullable</th>
              <th class={tableHead()}>Default</th>
              <th class={tableHead()}>PK</th>
            </tr>
          </thead>
          <tbody class={tableBody()}>
            {schema.columns.map((column) => (
              <tr key={column.name} class={tableRow()}>
                <td class={`${tableCell()} ${x(ui.fontMedium)}`}>
                  {column.name}
                </td>
                <td class={`${tableCell()} ${x(ui.fontMono, ui.textXs, ui.mutedText)}`}>
                  {column.type === "" ? "—" : column.type}
                </td>
                <td class={`${tableCell()} ${x(ui.mutedText)}`}>
                  {column.not_null ? "no" : "yes"}
                </td>
                <td class={`${tableCell()} ${x(ui.fontMono, ui.textXs, ui.mutedText)}`}>
                  {column.default_value ?? "—"}
                </td>
                <td class={tableCell()}>
                  {column.pk > 0 ? (
                    <span class={badge()}>{column.pk}</span>
                  ) : null}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </section>

    <section class={x(ui.flexCol, ui.gap2)}>
      <h2 class={x(ui.m0, ui.textSm, ui.fontSemibold, ui.mutedText)}>
        Indexes
      </h2>
      {schema.indexes.length === 0 ? (
        <p class={x(ui.m0, ui.textSm, ui.mutedText)}>No indexes.</p>
      ) : (
        <div class={tableContainer()}>
          <table class={table()}>
            <thead class={tableHeader()}>
              <tr class={tableRow()}>
                <th class={tableHead()}>Name</th>
                <th class={tableHead()}>Unique</th>
                <th class={tableHead()}>Columns</th>
              </tr>
            </thead>
            <tbody class={tableBody()}>
              {schema.indexes.map((index) => (
                <tr key={index.name} class={tableRow()}>
                  <td class={`${tableCell()} ${x(ui.fontMono, ui.textXs)}`}>
                    {index.name}
                  </td>
                  <td class={tableCell()}>{index.unique ? "yes" : "no"}</td>
                  <td class={`${tableCell()} ${x(ui.fontMono, ui.textXs)}`}>
                    {index.columns.join(", ")}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </section>

    <section class={x(ui.flexCol, ui.gap2)}>
      <h2 class={x(ui.m0, ui.textSm, ui.fontSemibold, ui.mutedText)}>
        Foreign keys
      </h2>
      {schema.foreign_keys.length === 0 ? (
        <p class={x(ui.m0, ui.textSm, ui.mutedText)}>No foreign keys.</p>
      ) : (
        <div class={tableContainer()}>
          <table class={table()}>
            <thead class={tableHeader()}>
              <tr class={tableRow()}>
                <th class={tableHead()}>From</th>
                <th class={tableHead()}>References</th>
              </tr>
            </thead>
            <tbody class={tableBody()}>
              {schema.foreign_keys.map((key) => (
                <tr key={`${key.from}:${key.table}.${key.to}`} class={tableRow()}>
                  <td class={`${tableCell()} ${x(ui.fontMono, ui.textXs)}`}>
                    {key.from}
                  </td>
                  <td class={`${tableCell()} ${x(ui.fontMono, ui.textXs)}`}>
                    {key.table}.{key.to}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </section>

    <section class={x(ui.flexCol, ui.gap2)}>
      <h2 class={x(ui.m0, ui.textSm, ui.fontSemibold, ui.mutedText)}>
        CREATE statement
      </h2>
      {schema.sql === null ? (
        <p class={x(ui.m0, ui.textSm, ui.mutedText)}>
          No CREATE statement found for this table.
        </p>
      ) : (
        <div class={x(s.preWrap)}>
          <CopyButton
            class={`${button({ variant: "ghost", size: "iconSm" })} ${x(s.copyCorner)}`}
            label="Copy CREATE statement"
            value={schema.sql ?? ""}
          />
          <pre class={x(ui.fontMono, ui.textXs, s.pre)}>
            {schema.sql}
          </pre>
        </div>
      )}
    </section>
  </div>
);
