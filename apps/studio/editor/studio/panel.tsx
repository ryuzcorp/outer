/**
 * The right panel: Chat and Properties tabs. Chat comes later; Properties
 * edits the selection. Selecting something never switches the tab.
 */

import * as stylex from "@stylexjs/stylex";
import { tabsList, tabsTab } from "coatx/tabs";
import { colors } from "coatx/tokens.stylex";
import { atom } from "ilha";

import { ariaFlag } from "../aria.ts";
import { Inspector } from "../inspector.tsx";
import type { InspectorProps } from "../inspector.tsx";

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
  readonly inspector: InspectorProps;
}

export const RightPanel = (props: PanelProps) => {
  const tab = atom<"chat" | "properties">("properties");
  const current = tab();

  return (
    <div {...stylex.attrs(styles.root)} data-panel="">
      <div {...stylex.attrs(styles.tabs)}>
        <div class={tabsList({ variant: "line" })} role="tablist">
          <button
            aria-selected={ariaFlag(current === "chat")}
            class={tabsTab({ selected: current === "chat", variant: "line" })}
            onclick={() => tab.set("chat")}
            role="tab"
            type="button"
          >
            Chat
          </button>
          <button
            aria-selected={ariaFlag(current === "properties")}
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
          Chat comes later. For now, change things on the canvas or in Properties.
        </p>
      ) : (
        <Inspector {...props.inspector} />
      )}
    </div>
  );
};
