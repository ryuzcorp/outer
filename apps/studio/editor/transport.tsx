import * as stylex from "@stylexjs/stylex";
import { frameCount } from "areia";
import type { Composition } from "areia";
import { button } from "coatx/button";
import { colors } from "coatx/tokens.stylex";
import type { AtomHandle } from "ilha";
import { ChevronLeft, ChevronRight, Pause, Play } from "lucide";

import { Icon } from "./icon.tsx";

const styles = stylex.create({
  bar: {
    alignItems: "center",
    display: "flex",
    gap: 4,
  },
  readout: {
    color: colors.mutedForeground,
    fontSize: 13,
    fontVariantNumeric: "tabular-nums",
    marginInline: 8,
  },
  status: {
    color: colors.destructive,
    flexGrow: 1,
    fontSize: 13,
    minWidth: 0,
    overflow: "hidden",
    textAlign: "right",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
  },
});

export interface TransportProps {
  readonly composition: Composition;
  readonly onStep: (frames: number) => void;
  readonly onToggle: () => void;
  readonly playing: boolean;
  readonly status: string;
  readonly time: AtomHandle<number>;
}

const Readout = ({ composition, time }: Pick<TransportProps, "composition" | "time">) => {
  const ms = time();
  const frame = Math.floor((ms * composition.frameRate) / 1000 + 1e-6);

  return (
    <output {...stylex.attrs(styles.readout)}>
      {Math.round(ms)} ms · frame {frame}/{frameCount(composition)}
    </output>
  );
};

const iconButton = button({ size: "iconSm", variant: "ghost" });

export const Transport = (props: TransportProps) => (
  <div {...stylex.attrs(styles.bar)}>
    <button
      aria-label={props.playing ? "Pause" : "Play"}
      class={iconButton}
      onclick={props.onToggle}
      type="button"
    >
      <Icon icon={props.playing ? Pause : Play} />
    </button>
    <button
      aria-label="Previous frame"
      class={iconButton}
      onclick={() => props.onStep(-1)}
      type="button"
    >
      <Icon icon={ChevronLeft} />
    </button>
    <button
      aria-label="Next frame"
      class={iconButton}
      onclick={() => props.onStep(1)}
      type="button"
    >
      <Icon icon={ChevronRight} />
    </button>
    <Readout composition={props.composition} time={props.time} />
    <span {...stylex.attrs(styles.status)} role="status">
      {props.status}
    </span>
  </div>
);
