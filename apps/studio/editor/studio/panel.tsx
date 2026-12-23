/**
 * The right panel: Chat and Properties tabs. Chat is an empty, clearly
 * labelled placeholder in this proof; Properties edits the selection.
 * Selecting something never switches the tab.
 */

import * as stylex from "@stylexjs/stylex";
import type { ProjectFiles } from "areia/project";
import { tabsList, tabsTab } from "coatx/tabs";
import { colors } from "coatx/tokens.stylex";
import { atom } from "ilha";

import { Inspector } from "../inspector.tsx";
import type { SelectedElement } from "../selection.ts";

const styles = stylex.create({
  chat: { color: colors.mutedForeground, fontSize: 14, lineHeight: 1.6, margin: 0, padding: 16 },
  root: {
    // The panel fills its column with one background: the inspector
    // inherits it instead of painting its own card.
    backgroundColor: colors.card,
    borderLeftColor: colors.border,
    borderLeftStyle: "solid",
    borderLeftWidth: 1,
    display: "flex",
    flexDirection: "column",
    flexShrink: 0,
    minHeight: 0,
    width: 300,
  },
  tabs: {
    flexShrink: 0,
    paddingLeft: 12,
    paddingRight: 12,
    paddingTop: 8,
  },
});

export interface PanelProps {
  readonly element: SelectedElement | null;
  readonly files: ProjectFiles;
  readonly onStyle: (id: string, property: string, value: string) => void;
  readonly onText: (value: string) => void;
}

export const RightPanel = (props: PanelProps) => {
  const tab = atom<"chat" | "properties">("properties");
  const current = tab();

  return (
    <div {...stylex.attrs(styles.root)} data-panel="">
      <div {...stylex.attrs(styles.tabs)}>
        <div class={tabsList({ variant: "line" })} role="tablist">
          <button
            aria-selected={current === "chat"}
            class={tabsTab({ selected: current === "chat", variant: "line" })}
            onclick={() => tab.set("chat")}
            role="tab"
            type="button"
          >
            Chat
          </button>
          <button
            aria-selected={current === "properties"}
            class={tabsTab({ selected: current === "properties", variant: "line" })}
            onclick={() => tab.set("properties")}
            role="tab"
            type="button"
          >
            Properties
          </button>
        </div>
      </div>
      {current === "chat" ? (
        <p {...stylex.attrs(styles.chat)}>
          Chat is not part of this proof. It will answer about the canvas here; for now, use
          Properties.
        </p>
      ) : (
        <Inspector
          element={props.element}
          files={props.files}
          onStyle={props.onStyle}
          onText={props.onText}
        />
      )}
    </div>
  );
};
