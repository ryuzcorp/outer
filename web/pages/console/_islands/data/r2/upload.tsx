// R2 writes: the folder modal and the upload button.
// Ported from Noite apps/noite/src/lib/storage/r2/upload.tsx @ 58a977a.
// Outer differences: the upload streams through the console PUT route (same
// guard as the reads), and New folder is a modal like the delete confirms
// — Noite's version is a details/popover closed through a live ref, which
// has no equivalent in the console islands.

import { atom } from "ilha";

import * as stylex from "@stylexjs/stylex";
import {
  Dialog,
  DialogBackdrop,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogTitle,
} from "@ilha/ui-sdk/dialog";
import { button } from "coatx/button";
import {
  dialogBackdrop,
  dialogContent,
  dialogDescription,
  dialogFooter,
  dialogHeader,
  dialogTitle,
} from "coatx/dialog";
import { fieldError, fieldLabel } from "coatx/field";
import { input } from "coatx/input";
import { x, ui } from "../../ui.stylex.ts";
import { ariaState } from "../../popover.ts";
import { FolderIcon, UploadIcon } from "../../icons.tsx";

const s = stylex.create({
  newFolderLabel: {
    display: "none",
    "@media (min-width: 640px)": { display: "inline" },
  },
});
/** Create-folder modal: one name, validated here and again by the server
 * (which stores a zero-byte marker object at `<prefix><name>/`). */
export function NewFolderButton({
  busy,
  disabled,
  onCreate,
}: {
  busy: boolean;
  disabled: boolean;
  onCreate: (name: string) => void;
}) {
  const open = atom(false);
  const name = atom("");

  const cleaned = name().trim();

  const invalid =
    cleaned !== "" &&
    (cleaned.includes("/") || cleaned === ".." || cleaned === ".");

  const valid = cleaned !== "" && !invalid;

  const close = () => {
    open.set(false);
    name.set("");
  };

  return (
    <>
      <button
        type="button"
        class={button({ variant: "ghost", size: "sm" })}
        aria-label="Create folder"
        title="Create folder"
        disabled={disabled}
        onclick={() => {
          open.set(true);
        }}
      >
        <FolderIcon />
        <span class={x(s.newFolderLabel)}>New folder</span>
      </button>
      <Dialog
        open={open()}
        onOpenChange={(next) => {
          if (!next) {
            close();
          }
        }}
      >
        <DialogBackdrop class={dialogBackdrop()} />
        <DialogContent class={dialogContent({ size: "sm" })}>
          <div class={dialogHeader()}>
            <DialogTitle class={dialogTitle()}>New folder</DialogTitle>
            <DialogDescription class={dialogDescription()}>
              A zero-byte marker object is stored for the new prefix.
            </DialogDescription>
          </div>
          <label class={fieldLabel()} for="r2-new-folder">
            Folder name
            <input
              id="r2-new-folder"
              class={input({ size: "sm", invalid })}
              type="text"
              placeholder="photos"
              value={name()}
              oninput={(event) => {
                name.set(event.currentTarget.value);
              }}
            />
          </label>
          {invalid ? (
            <p class={fieldError()}>
              A folder name cannot contain a slash.
            </p>
          ) : null}
          <div class={dialogFooter()}>
            <DialogClose class={button({ variant: "ghost" })}>
              Cancel
            </DialogClose>
            <button
              type="button"
              class={button({ variant: "secondary" })}
              disabled={busy || disabled || !valid}
              onclick={() => {
                if (!valid) {
                  return;
                }
                onCreate(cleaned);
                close();
              }}
            >
              Create
            </button>
          </div>
        </DialogContent>
      </Dialog>
    </>
  );
}

/** Upload button: a hidden multi-file input (uncontrolled — a file input
 * cannot be driven by value) inside its label, so clicking the button
 * opens the picker with no DOM lookup. The input remounts after every
 * pick (`key`), so picking the same file twice fires again. */
export function UploadButton({
  busy,
  disabled,
  onUpload,
}: {
  busy: boolean;
  disabled: boolean;
  onUpload: (files: File[]) => void;
}) {
  const pick = atom(0);

  if (disabled) {
    return (
      <span
        class={button({ variant: "secondary", size: "sm", disabled: true })}
        title="Uploads need the app owner's session"
        aria-disabled="true"
      >
        <UploadIcon />
        Upload
      </span>
    );
  }

  return (
    <label
      class={button({ variant: "secondary", size: "sm", disabled: busy })}
      title="Upload files"
      aria-disabled={ariaState(busy)}
    >
      <input
        key={pick()}
        class={x(ui.hidden)}
        type="file"
        multiple
        aria-label="Upload files"
        onchange={(event) => {
          const files = [...(event.currentTarget.files ?? [])];
          pick.set(pick() + 1);
          if (files.length > 0) {
            onUpload(files);
          }
        }}
      />
      <UploadIcon />
      Upload
    </label>
  );
}
