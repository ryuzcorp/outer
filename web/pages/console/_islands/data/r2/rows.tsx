// R2 listing rows: the list table and the dense columns view.
// Ported from Noite apps/noite/src/lib/storage/r2/rows.tsx @ 58a977a.
// Outer differences: folder navigation is a button (Outer routes by app
// view, not by storage URL, so Noite's Link/useLink have no target),
// icons come from the console set, dates/sizes from data/shared.

import * as stylex from "@stylexjs/stylex";
import { Checkbox, CheckboxIndicator } from "@ilha/ui-sdk/checkbox";
import { button } from "coatx/button";
import { checkbox, checkboxIndicator } from "coatx/checkbox";
import { item } from "coatx/item";
import {
  table,
  tableBody,
  tableCell,
  tableHead,
  tableHeader,
  tableRow,
} from "coatx/table";

import { x, ui } from "../../ui.stylex.ts";
import {
  FileIcon,
  FolderIcon,
  ImageIcon,
} from "../../icons.tsx";
import {
  formatAgo,
  formatBytes,
  formatDateTime,
  previewKind,
  type PreviewKind,
} from "../shared.tsx";
import type { R2Folder, R2Object } from "../../actions/data-r2.ts";

const s = stylex.create({
  checkCell: { width: "2.5rem" },
  nameCell: { maxWidth: "13rem" },
  typeCell: { maxWidth: "10rem" },
  stickyHead: { position: "sticky", top: 0 },
  checkStop: { display: "inline-flex" },
});

function FileTypeIcon({ kind }: { kind: PreviewKind }) {
  if (kind === "image") {
    return <ImageIcon />;
  }

  return <FileIcon />;
}

function RowCheck({
  checked,
  label,
  onChange,
}: {
  checked: boolean;
  label: string;
  onChange: (on: boolean) => void;
}) {
  return (
    <span
      class={x(s.checkStop)}
      onclick={(event) => {
        event.stopPropagation();
      }}
    >
      <Checkbox
        aria-label={label}
        checked={checked}
        onCheckedChange={(value) => {
          onChange(value === true);
        }}
        class={(state) => checkbox({ checked: state.checked })}
      >
        <CheckboxIndicator
          keepMounted
          class={(state) => checkboxIndicator({ checked: state.checked })}
        >
          ✓
        </CheckboxIndicator>
      </Checkbox>
    </span>
  );
}

/** List view: a table of the current folder, folders first, with a checkbox
 * per file and the multi-select bar above it. */
export function R2ListRows({
  canWrite,
  checked,
  files,
  folders,
  onOpen,
  onOpenFolder,
  onToggle,
  onToggleAll,
  selected,
}: {
  canWrite: boolean;
  checked: Set<string>;
  files: R2Object[];
  folders: R2Folder[];
  onOpen: (key: string) => void;
  onOpenFolder: (prefix: string) => void;
  onToggle: (key: string, on: boolean) => void;
  onToggleAll: (on: boolean) => void;
  selected: string | null;
}) {
  const allChecked =
    files.length > 0 && files.every((object) => checked.has(object.key));

  return (
    <div class={x(ui.minH0, ui.flex1, ui.overflowAuto)}>
      <table class={`${table()} ${x(ui.wFull)}`}>
        <thead class={`${tableHeader()} ${x(s.stickyHead)}`}>
          <tr class={tableRow()}>
            {canWrite ? (
              <th class={`${tableHead()} ${x(s.checkCell)}`}>
                <RowCheck
                  label="Select all files on this page"
                  checked={allChecked}
                  onChange={onToggleAll}
                />
              </th>
            ) : null}
            <th class={`${tableHead()} ${x(ui.whitespaceNowrap)}`}>Name</th>
            <th class={`${tableHead()} ${x(ui.whitespaceNowrap)}`}>Type</th>
            <th class={`${tableHead()} ${x(ui.whitespaceNowrap)}`}>Size</th>
            <th class={`${tableHead()} ${x(ui.whitespaceNowrap)}`}>
              Last modified
            </th>
          </tr>
        </thead>
        <tbody class={tableBody()}>
          {folders.map((folder) => (
            <tr key={folder.prefix} class={tableRow()}>
              {canWrite ? <td class={tableCell()} /> : null}
              <td class={`${tableCell()} ${x(s.nameCell)}`}>
                <button
                  type="button"
                  class={`${button({ variant: "link", size: "sm" })} ${x(ui.minW0)}`}
                  title={folder.prefix}
                  onclick={() => {
                    onOpenFolder(folder.prefix);
                  }}
                >
                  <FolderIcon />
                  <span class={x(ui.truncate)}>{folder.name}</span>
                </button>
              </td>
              <td class={`${tableCell()} ${x(ui.textXs, ui.opacity60)}`}>Folder</td>
              <td class={`${tableCell()} ${x(ui.textXs, ui.opacity60)}`}>—</td>
              <td class={`${tableCell()} ${x(ui.textXs, ui.opacity60)}`}>—</td>
            </tr>
          ))}
          {files.map((object) => (
            <tr
              key={object.key}
              class={tableRow({ selected: selected === object.key })}
              onclick={() => {
                onOpen(object.key);
              }}
            >
              {canWrite ? (
                <td class={tableCell()}>
                  <RowCheck
                    label={`Select ${object.name}`}
                    checked={checked.has(object.key)}
                    onChange={(on) => {
                      onToggle(object.key, on);
                    }}
                  />
                </td>
              ) : null}
              <td class={`${tableCell()} ${x(s.nameCell)}`}>
                <span class={x(ui.flex, ui.itemsCenter, ui.gap2, ui.minW0)}>
                  <FileTypeIcon kind={previewKind(object.contentType)} />
                  <span class={x(ui.truncate)} title={object.key}>
                    {object.name}
                  </span>
                </span>
              </td>
              <td
                class={`${tableCell()} ${x(ui.textXs, ui.opacity70, ui.truncate)} ${x(s.typeCell)}`}
                title={object.contentType ?? undefined}
              >
                {object.contentType ?? "—"}
              </td>
              <td class={`${tableCell()} ${x(ui.textXs, ui.tabularNums)}`}>
                {formatBytes(object.size)}
              </td>
              <td
                class={`${tableCell()} ${x(ui.textXs, ui.whitespaceNowrap)}`}
                title={formatDateTime(object.lastModified)}
              >
                {formatAgo(object.lastModified)}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

/** Columns view: the same folder as one dense column beside the detail
 * panel — the compact presentation of a large listing. */
export function R2ColumnRows({
  canWrite,
  checked,
  files,
  folders,
  onOpen,
  onOpenFolder,
  onToggle,
  selected,
}: {
  canWrite: boolean;
  checked: Set<string>;
  files: R2Object[];
  folders: R2Folder[];
  onOpen: (key: string) => void;
  onOpenFolder: (prefix: string) => void;
  onToggle: (key: string, on: boolean) => void;
  selected: string | null;
}) {
  return (
    <div class={x(ui.minH0, ui.flex1, ui.overflowAuto)}>
      <ul class={x(ui.m0, ui.p2, ui.flexCol, ui.gap05)}>
        {folders.map((folder) => (
          <li key={folder.prefix} class={x(ui.minW0)}>
            <button
              type="button"
              class={`${item({ size: "sm" })} ${x(ui.wFull)}`}
              title={folder.prefix}
              onclick={() => {
                onOpenFolder(folder.prefix);
              }}
            >
              <FolderIcon />
              <span class={x(ui.minW0, ui.flex1, ui.truncate)}>
                {folder.name}
              </span>
            </button>
          </li>
        ))}
        {files.map((object) => (
          <li key={object.key} class={x(ui.minW0)}>
            <button
              type="button"
              class={`${item({ size: "sm", selected: selected === object.key })} ${x(ui.wFull)}`}
              onclick={() => {
                onOpen(object.key);
              }}
            >
              {canWrite ? (
                <RowCheck
                  label={`Select ${object.name}`}
                  checked={checked.has(object.key)}
                  onChange={(on) => {
                    onToggle(object.key, on);
                  }}
                />
              ) : null}
              <FileTypeIcon kind={previewKind(object.contentType)} />
              <span class={x(ui.minW0, ui.flex1, ui.truncate)} title={object.key}>
                {object.name}
              </span>
              <span class={x(ui.shrink0, ui.textXs, ui.tabularNums, ui.opacity50)}>
                {formatBytes(object.size)}
              </span>
            </button>
          </li>
        ))}
      </ul>
    </div>
  );
}
