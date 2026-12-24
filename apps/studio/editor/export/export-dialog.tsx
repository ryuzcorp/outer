/**
 * Export: the header button and its dialog. Picture and video act on the
 * selected artboard, drawn in sandboxed frames of their own.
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
import { PicturePanel } from "./picture-panel.tsx";
import { styles } from "./styles.ts";
import { VideoPanel } from "./video-panel.tsx";

export interface ExportButtonProps {
  readonly artboards: readonly Artboard[];
  readonly selected: string | null;
  /** The files the canvas shows. */
  readonly files: ProjectFiles;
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

type Tab = "picture" | "video";

const TABS: readonly { readonly value: Tab; readonly label: string }[] = [
  { label: "Picture", value: "picture" },
  { label: "Video", value: "video" },
];

/** The dialog's body: what the project can become. */
const ExportBody = ({ artboards, build, files, selected, time }: ExportButtonProps) => {
  const tab = atom<Tab>("picture");
  // Another tab would drop the panel that is exporting, so they wait.
  const busy = atom(false);
  const board = artboards.find((entry) => entry.id === selected) ?? null;
  const { assets, compiled } = build.current;

  if (board === null || compiled === null) {
    return <p {...stylex.attrs(styles.note)}>Select an artboard to export it.</p>;
  }

  const source = { artboard: board, assets, compiled };
  const current = tab();

  return (
    <Tabs
      onValueChange={(value) => tab.set(value ?? "picture")}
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
        {current === "picture" ? (
          <PicturePanel
            key={`picture:${board.id}`}
            onBusy={(value) => busy.set(value)}
            source={source}
            time={time(board.id)}
          />
        ) : null}
      </TabsPanel>
      <TabsPanel value="video">
        {current === "video" ? (
          <VideoPanel
            key={`video:${board.id}`}
            files={files}
            onBusy={(value) => busy.set(value)}
            source={source}
            time={time(board.id)}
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
