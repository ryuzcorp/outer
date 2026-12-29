/**
 * Export: the header button and its dialog. Picture and video act on the
 * selected artboard, drawn in sandboxed frames of their own; the website is
 * made of every artboard that has an address.
 */

import * as stylex from "@stylexjs/stylex";
import type { CompiledProject } from "areia/compiler";
import type { ProjectFiles } from "areia/project";
import type { Artboard } from "areia/stage";
import { Dialog, DialogBackdrop, DialogContent, DialogTitle } from "@ilha/ui-sdk/dialog";
import { Tabs, TabsList, TabsPanel, TabsTab } from "@ilha/ui-sdk/tabs";
import { button } from "coatx/button";
import { dialogBackdrop, dialogContent, dialogTitle } from "coatx/dialog";
import { tabsList, tabsTab } from "coatx/tabs";
import { atom } from "ilha";
import { Download, X } from "lucide";

import { Icon } from "../icon.tsx";
import type { ExportSource } from "./frame.ts";
import { PicturePanel } from "./picture-panel.tsx";
import { styles } from "./styles.ts";
import { VideoPanel } from "./video-panel.tsx";
import { WebsitePanel } from "./website-panel.tsx";

export interface ExportButtonProps {
  readonly artboards: readonly Artboard[];
  readonly selected: string | null;
  /** The files the canvas shows, media lines standing for their bytes. */
  readonly files: ProjectFiles;
  /** The newest build the canvas shows. */
  readonly build: {
    readonly current: {
      readonly assetsFor: (entry: string) => {
        readonly assets: ReadonlyMap<string, string>;
        readonly complete: boolean;
        readonly over: string | null;
      };
      readonly exportBlock: (entry: string) => string | null;
      readonly exportBlockAll: () => string | null;
      readonly compiled: CompiledProject | null;
    };
  };
  /** Where an artboard's timeline stands, in milliseconds. */
  readonly time: (id: string) => number;
}

type Tab = "picture" | "video" | "website";

const TABS: readonly { readonly value: Tab; readonly label: string }[] = [
  { label: "Picture", value: "picture" },
  { label: "Video", value: "video" },
  { label: "Website", value: "website" },
];

const DELETED = "The export stopped because the artboard was deleted.";

/** What the dialog draws: the board's build, or why it cannot be drawn. */
interface DialogSource {
  readonly blocked: string | null;
  readonly source: ExportSource | null;
}

const exportSource = (build: ExportButtonProps["build"], board: Artboard | null): DialogSource => {
  const { compiled } = build.current;
  // The board's pictures still load, failed, or outgrow its frame: the
  // dialog says why instead of drawing without them.
  const blocked = board === null ? null : build.current.exportBlock(board.file);
  const framed = board === null || compiled === null ? null : build.current.assetsFor(board.file);

  if (
    board === null ||
    compiled === null ||
    framed === null ||
    framed.over !== null ||
    !framed.complete ||
    blocked !== null
  ) {
    return { blocked, source: null };
  }

  return { blocked, source: { artboard: board, assets: framed.assets, compiled } };
};

/** The dialog's body: what the project can become. */
const ExportBody = ({ artboards, build, files, selected, time }: ExportButtonProps) => {
  const board = artboards.find((entry) => entry.id === selected) ?? null;
  // With nothing selected, the website is what can be exported right away.
  const tab = atom<Tab>(board === null ? "website" : "picture");
  // Another tab would drop the panel that is exporting, so they wait.
  const busy = atom(false);

  const tracker = atom.lazy<{ deleted: boolean; exporting: string | null }>(
    () => ({ deleted: false, exporting: null }),
    { snapshot: false },
  )();

  const { blocked, source } = exportSource(build, board);
  const current = tab();

  if (tracker.exporting !== null && !artboards.some((entry) => entry.id === tracker.exporting)) {
    tracker.deleted = true;
    tracker.exporting = null;
  } else if (source !== null) {
    tracker.deleted = false;
  }

  const onBusy = (value: boolean): void => {
    if (value) {
      tracker.exporting = board?.id ?? null;
      tracker.deleted = false;
    } else {
      tracker.exporting = null;
    }

    busy.set(value);
  };

  return (
    <Tabs
      onValueChange={(value) => {
        tracker.deleted = false;
        tab.set(value ?? "picture");
      }}
      value={current}
      {...stylex.attrs(styles.panel)}
    >
      <TabsList class={tabsList({ variant: "line" })}>
        {TABS.map(({ label, value }) => (
          <TabsTab
            key={value}
            class={tabsTab({ selected: current === value, variant: "line" })}
            disabled={busy() && current !== value}
            value={value}
          >
            {label}
          </TabsTab>
        ))}
      </TabsList>
      <TabsPanel value="picture">
        {current === "picture" && source !== null ? (
          <PicturePanel
            key={`picture:${source.artboard.id}`}
            onBusy={onBusy}
            source={source}
            time={time(source.artboard.id)}
          />
        ) : null}
      </TabsPanel>
      <TabsPanel value="video">
        {current === "video" && source !== null ? (
          <VideoPanel
            key={`video:${source.artboard.id}`}
            files={files}
            onBusy={onBusy}
            source={source}
            time={time(source.artboard.id)}
          />
        ) : null}
      </TabsPanel>
      {current !== "website" && source === null && tracker.deleted ? (
        <p
          {...stylex.attrs(styles.status, styles.failed)}
          data-export-status="failed"
          role="status"
        >
          {DELETED}
        </p>
      ) : null}
      {current !== "website" && source === null && !tracker.deleted ? (
        <p {...stylex.attrs(styles.note)} role="status">
          {blocked ?? "Select an artboard to export it."}
        </p>
      ) : null}
      <TabsPanel value="website">
        {current === "website" ? (
          <WebsitePanel
            key="website"
            artboards={artboards}
            blocked={build.current.exportBlockAll()}
            files={files}
            onBusy={onBusy}
          />
        ) : null}
      </TabsPanel>
    </Tabs>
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
