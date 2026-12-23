/**
 * The right panel: Chat and Properties tabs. Chat is an empty, clearly
 * labelled placeholder in this proof; Properties edits the selection.
 * Selecting something never switches the tab.
 */

import * as stylex from "@stylexjs/stylex";
import type { ProjectFiles } from "areia/project";
import { atom } from "ilha";

import { Inspector } from "../inspector.tsx";
import type { SelectedElement } from "../selection.ts";

const styles = stylex.create({
  chat: { fontSize: 14, lineHeight: 1.6, padding: 16 },
  root: {
    borderLeftStyle: "solid",
    borderLeftWidth: 1,
    display: "flex",
    flexDirection: "column",
    width: 300,
  },
  tab: {
    backgroundColor: "transparent",
    border: 0,
    borderBottomStyle: "solid",
    borderBottomWidth: 2,
    cursor: "pointer",
    flexGrow: 1,
    fontSize: 13,
    fontWeight: 600,
    padding: "10px 0",
  },
  tabActive: { borderBottomColor: "#4f46e5", color: "#4f46e5" },
  tabIdle: { borderBottomColor: "transparent", color: "#64748b" },
  tabs: { display: "flex" },
});

export interface PanelProps {
  readonly dark: boolean;
  readonly element: SelectedElement | null;
  readonly files: ProjectFiles;
  readonly onStyle: (id: string, property: string, value: string) => void;
  readonly onText: (value: string) => void;
}

export const RightPanel = (props: PanelProps) => {
  const tab = atom<"chat" | "properties">("properties");

  const chrome = props.dark
    ? { background: "#1e293b", border: "#334155", text: "#e2e8f0" }
    : { background: "#ffffff", border: "#e2e8f0", text: "#0f172a" };

  return (
    <div
      {...stylex.attrs(styles.root)}
      data-panel=""
      style={{
        backgroundColor: chrome.background,
        borderColor: chrome.border,
        color: chrome.text,
      }}
    >
      <div {...stylex.attrs(styles.tabs)} role="tablist">
        <button
          {...stylex.attrs(styles.tab, tab() === "chat" ? styles.tabActive : styles.tabIdle)}
          onclick={() => tab.set("chat")}
          role="tab"
          type="button"
        >
          Chat
        </button>
        <button
          {...stylex.attrs(styles.tab, tab() === "properties" ? styles.tabActive : styles.tabIdle)}
          onclick={() => tab.set("properties")}
          role="tab"
          type="button"
        >
          Properties
        </button>
      </div>
      {tab() === "chat" ? (
        <p {...stylex.attrs(styles.chat)}>
          Chat is not part of this proof. It will answer about the canvas here; for now, use
          Properties.
        </p>
      ) : (
        <Inspector
          dark={props.dark}
          element={props.element}
          files={props.files}
          onStyle={props.onStyle}
          onText={props.onText}
        />
      )}
    </div>
  );
};
