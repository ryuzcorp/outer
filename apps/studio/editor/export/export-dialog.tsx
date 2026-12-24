/**
 * Export: the header button and its dialog. Pictures act on the selected
 * artboard, drawn in a sandboxed frame of their own.
 */

import * as stylex from "@stylexjs/stylex";
import type { CompiledProject } from "areia/compiler";
import type { Artboard } from "areia/stage";
import { Dialog, DialogBackdrop, DialogContent, DialogTitle } from "@ilha/ui-sdk/dialog";
import { button } from "coatx/button";
import { dialogBackdrop, dialogContent, dialogTitle } from "coatx/dialog";
import { atom, watch } from "ilha";
import { Download, X } from "lucide";

import { Icon } from "../icon.tsx";
import { download, fileName } from "./files.ts";
import { ExportError, stopWhenHidden } from "./frame.ts";
import type { ExportSource } from "./frame.ts";
import { renderPicture } from "./picture.ts";
import { styles } from "./styles.ts";

export interface ExportButtonProps {
  readonly artboards: readonly Artboard[];
  readonly selected: string | null;
  /** The newest build the canvas shows. */
  readonly build: {
    readonly current: {
      readonly assets: ReadonlyMap<string, string>;
      readonly compiled: CompiledProject | null;
    };
  };
  /** Where an artboard's timeline stands, in milliseconds. */
  readonly time: (id: string) => number;
}

type Job =
  | { readonly state: "idle" }
  | { readonly state: "working" }
  | { readonly state: "done"; readonly message: string }
  | { readonly state: "failed"; readonly message: string };

const FAILED = "The export failed. Try again.";

/** How large the preview box is, in CSS pixels. */
const PREVIEW = { height: 220, width: 420 };

/** What can still be stopped: the newest preview and the running export. */
interface Running {
  preview: AbortController | null;
  save: AbortController | null;
}

interface Preview {
  readonly url: string | null;
  readonly error: string | null;
}

const PicturePanel = ({
  board,
  source,
  time,
}: {
  readonly board: Artboard;
  readonly source: ExportSource;
  readonly time: number;
}) => {
  const scale = atom(2);
  const full = atom(false);
  const transparent = atom(false);
  const job = atom<Job>({ state: "idle" });
  const preview = atom<Preview>({ error: null, url: null }, { snapshot: false });

  const running = atom.lazy((): Running => ({ preview: null, save: null }), { snapshot: false });

  // A timeline artboard shows its current moment; anything else, all of it
  // after its entrance.
  const ms = board.duration === undefined ? null : time;

  const show = async (): Promise<void> => {
    running().preview?.abort();
    const controller = new AbortController();
    running().preview = controller;
    const unwatch = stopWhenHidden(controller);

    const width = Math.max(1, board.width);
    const height = Math.max(1, board.height);
    const shrink = Math.min(1, PREVIEW.width / width, PREVIEW.height / height);

    try {
      const blob = await renderPicture(source, {
        full: full(),
        ms,
        // Twice the box, so it stays sharp on dense screens.
        scale: Math.max(0.01, Math.min(4, shrink * 2)),
        signal: controller.signal,
        transparent: transparent(),
      });

      if (running().preview === controller) {
        const url = URL.createObjectURL(blob);
        URL.revokeObjectURL(preview().url ?? "");
        preview.set({ error: null, url });
      }
    } catch (error) {
      if (running().preview === controller) {
        preview.set({ error: error instanceof ExportError ? error.message : FAILED, url: null });
      }
    } finally {
      unwatch();
    }
  };

  const save = async (): Promise<void> => {
    const controller = new AbortController();
    running().save = controller;
    const unwatch = stopWhenHidden(controller);
    const size = scale();
    const name = fileName(board.name, "png", size === 1 ? "" : `@${String(size)}x`);
    job.set({ state: "working" });

    try {
      const blob = await renderPicture(source, {
        full: full(),
        ms,
        scale: size,
        signal: controller.signal,
        transparent: transparent(),
      });

      download(blob, name);
      job.set({ message: `Saved ${name}.`, state: "done" });
    } catch (error) {
      job.set({ message: error instanceof ExportError ? error.message : FAILED, state: "failed" });
    } finally {
      unwatch();
    }
  };

  watch.once(() => {
    void show();

    return () => {
      running().preview?.abort();
      running().preview = null;
      running().save?.abort();
      URL.revokeObjectURL(preview().url ?? "");
    };
  });

  const current = job();
  const shown = preview();
  const pixels = `${String(Math.round(board.width * scale()))} × ${String(Math.round(board.height * scale()))} px`;

  return (
    <div {...stylex.attrs(styles.panel)} data-export-picture="">
      <div {...stylex.attrs(styles.preview, transparent() && styles.checkered)}>
        {shown.url === null ? (
          <p {...stylex.attrs(styles.note)} role="status">
            {shown.error ?? "Drawing a preview…"}
          </p>
        ) : (
          <img alt={`Preview of ${board.name}`} src={shown.url} {...stylex.attrs(styles.shot)} />
        )}
      </div>
      <p {...stylex.attrs(styles.note)}>
        {board.name}
        {ms === null ? "" : ` at ${(ms / 1000).toFixed(2)} s`}
        {full() ? `, ${String(Math.round(board.width * scale()))} px wide` : `, ${pixels}`}
      </p>
      <label {...stylex.attrs(styles.field)}>
        Size
        <select
          {...stylex.attrs(styles.select)}
          name="scale"
          onchange={(event) => scale.set(Number(event.currentTarget.value))}
          value={String(scale())}
        >
          <option value="1">1x</option>
          <option value="2">2x</option>
          <option value="3">3x</option>
        </select>
      </label>
      {board.duration === undefined ? (
        <label {...stylex.attrs(styles.check)}>
          <input
            checked={full()}
            name="full"
            onchange={(event) => {
              full.set(event.currentTarget.checked);
              void show();
            }}
            type="checkbox"
          />
          Whole page, as tall as its content
        </label>
      ) : null}
      <label {...stylex.attrs(styles.check)}>
        <input
          checked={transparent()}
          name="transparent"
          onchange={(event) => {
            transparent.set(event.currentTarget.checked);
            void show();
          }}
          type="checkbox"
        />
        Transparent background
      </label>
      <p
        {...stylex.attrs(styles.status, current.state === "failed" && styles.failed)}
        data-export-status={current.state}
        role="status"
      >
        {current.state === "done" || current.state === "failed" ? current.message : ""}
      </p>
      <div {...stylex.attrs(styles.actions)}>
        <button
          class={button({ disabled: current.state === "working", size: "sm" })}
          disabled={current.state === "working"}
          onclick={() => {
            void save();
          }}
          type="button"
        >
          {current.state === "working" ? "Drawing…" : "Download PNG"}
        </button>
      </div>
    </div>
  );
};

/** The dialog's body: what the selected artboard can become. */
const ExportBody = ({ artboards, build, selected, time }: ExportButtonProps) => {
  const board = artboards.find((entry) => entry.id === selected) ?? null;
  const { assets, compiled } = build.current;

  if (board === null || compiled === null) {
    return <p {...stylex.attrs(styles.note)}>Select an artboard to export it.</p>;
  }

  return (
    <PicturePanel
      key={`picture:${board.id}`}
      board={board}
      source={{ artboard: board, assets, compiled }}
      time={time(board.id)}
    />
  );
};

export const ExportButton = (props: ExportButtonProps) => {
  const open = atom(false);

  return (
    <>
      <button
        class={button({ size: "sm", variant: "outline" })}
        data-export=""
        onclick={() => open.set(true)}
        type="button"
      >
        <Icon icon={Download} />
        Export
      </button>
      <Dialog onOpenChange={(next) => open.set(next)} open={open()}>
        <DialogBackdrop class={dialogBackdrop()} />
        <DialogContent class={`${dialogContent()} ${stylex.attrs(styles.content).class ?? ""}`}>
          <div {...stylex.attrs(styles.head)}>
            <DialogTitle class={dialogTitle()}>Export</DialogTitle>
            <button
              aria-label="Close"
              class={button({ size: "iconSm", variant: "ghost" })}
              onclick={() => open.set(false)}
              type="button"
            >
              <Icon icon={X} />
            </button>
          </div>
          {open() ? <ExportBody key="body" {...props} /> : null}
        </DialogContent>
      </Dialog>
    </>
  );
};
