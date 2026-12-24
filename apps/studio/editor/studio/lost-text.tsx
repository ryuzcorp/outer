/**
 * A quiet bar for typed words that could not be saved, so they can still be
 * copied.
 */

import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { colors } from "coatx/tokens.stylex";
import { atom } from "ilha";
import { Check, Copy, X } from "lucide";

import { Icon } from "../icon.tsx";

const styles = stylex.create({
  bar: {
    alignItems: "center",
    backgroundColor: colors.muted,
    borderBottomColor: colors.border,
    borderBottomStyle: "solid",
    borderBottomWidth: 1,
    color: colors.foreground,
    display: "flex",
    flexShrink: 0,
    fontSize: 13,
    gap: 8,
    padding: "6px 12px",
  },
  message: {
    flexShrink: 0,
    margin: 0,
  },
  text: {
    backgroundColor: colors.background,
    borderColor: colors.border,
    borderRadius: 4,
    borderStyle: "solid",
    borderWidth: 1,
    color: colors.foreground,
    flexGrow: 1,
    fontFamily: "inherit",
    minWidth: 0,
    overflow: "hidden",
    padding: "2px 6px",
    textOverflow: "ellipsis",
    userSelect: "text",
    whiteSpace: "nowrap",
  },
});

const copyButton = button({ size: "sm", variant: "outline" });
const dismissButton = button({ size: "iconSm", variant: "ghost" });

const copyToClipboard = async (text: string): Promise<boolean> => {
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);

      return true;
    }
  } catch {
    // Fall back to a hidden selection when clipboard permission is unavailable.
  }

  const area = document.createElement("textarea");
  area.value = text;
  area.style.position = "fixed";
  area.style.opacity = "0";
  document.body.append(area);
  area.select();
  const ok = document.execCommand("copy");
  area.remove();

  return ok;
};

export interface LostText {
  /** Why they were not saved, in a sentence. */
  readonly reason: string;
  readonly text: string;
}

export interface LostTextNoticeProps {
  readonly lost: LostText | null;
  readonly hidden: boolean;
  readonly onDismiss: () => void;
}

export const LostTextNotice = (props: LostTextNoticeProps) => {
  const copied = atom<string | null>(null);

  if (props.hidden || props.lost === null) {
    return null;
  }

  const { reason, text } = props.lost;
  const done = copied() === text;

  return (
    <div {...stylex.attrs(styles.bar)} data-lost-text="" role="status">
      <p {...stylex.attrs(styles.message)}>{reason}</p>
      <span {...stylex.attrs(styles.text)} data-lost-text-value="" title={text}>
        {text}
      </span>
      <button
        class={copyButton}
        onclick={() => {
          void copyToClipboard(text).then((ok) => {
            if (ok) {
              copied.set(text);
            }
          });
        }}
        type="button"
      >
        <Icon icon={done ? Check : Copy} />
        {done ? "Copied" : "Copy text"}
      </button>
      <button
        aria-label="Dismiss"
        class={dismissButton}
        onclick={props.onDismiss}
        title="Dismiss"
        type="button"
      >
        <Icon icon={X} />
      </button>
    </div>
  );
};
