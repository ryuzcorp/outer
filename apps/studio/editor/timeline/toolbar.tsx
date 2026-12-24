/** The strip above the lanes: show or hide, playback and the length. */
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { colors } from "coatx/tokens.stylex";
import { ChevronDown, ChevronLeft, ChevronRight, ChevronUp, Pause, Play, Repeat } from "lucide";

import { Icon } from "../icon.tsx";
import { NumberField } from "./fields.tsx";
import type { Surface } from "./lanes.tsx";

const styles = stylex.create({
  length: {
    alignItems: "center",
    color: colors.mutedForeground,
    display: "flex",
    flexShrink: 0,
    gap: 6,
    whiteSpace: "nowrap",
    width: 140,
  },
  readout: {
    color: colors.mutedForeground,
    fontVariantNumeric: "tabular-nums",
    marginInline: 8,
    whiteSpace: "nowrap",
  },
  status: {
    color: colors.destructive,
    flexGrow: 1,
    minWidth: 0,
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
  },
  title: { fontWeight: 600, marginInline: 4 },
  toolbar: {
    alignItems: "center",
    display: "flex",
    flexShrink: 0,
    flexWrap: "wrap",
    gap: 4,
    minHeight: 36,
    paddingInline: 8,
  },
});

const iconButton = button({ size: "iconSm", variant: "ghost" });
const textButton = button({ size: "sm", variant: "ghost" });
const onButton = button({ size: "sm", variant: "secondary" });

/** A sequence's length in seconds. */
export const Length = ({
  duration,
  onDuration,
}: {
  readonly duration: number;
  readonly onDuration: (ms: number) => void;
}) => (
  <div {...stylex.attrs(styles.length)}>
    <NumberField
      inline
      label="Length (s)"
      max={3600}
      min={0.1}
      name="length"
      onCommit={(value) => {
        onDuration(Math.round(value * 1000));

        return true;
      }}
      step={0.1}
      value={duration / 1000}
    />
  </div>
);

export const Status = ({ message }: { readonly message: string }) => (
  <span {...stylex.attrs(styles.status)} role="status" title={message}>
    {message}
  </span>
);

export interface ToolbarProps {
  /** A sequence's length; absent for a page or an image. */
  readonly duration: number | undefined;
  readonly loop: boolean;
  readonly message: string;
  readonly onDuration: (ms: number) => void;
  /** Present while the ruler is zoomed: back to showing everything. */
  readonly onFit: (() => void) | undefined;
  readonly onLoop: () => void;
  readonly onOpen: () => void;
  readonly onStep: (frames: number) => void;
  readonly onToggle: () => void;
  readonly open: boolean;
  readonly playing: boolean;
  readonly surface: Surface;
}

export const Toolbar = (props: ToolbarProps) => (
  <div {...stylex.attrs(styles.toolbar)}>
    <button
      aria-expanded={props.open ? "true" : "false"}
      aria-label={props.open ? "Hide the timeline" : "Show the timeline"}
      class={iconButton}
      onclick={props.onOpen}
      type="button"
    >
      <Icon icon={props.open ? ChevronDown : ChevronUp} />
    </button>
    <span {...stylex.attrs(styles.title)}>Timeline</span>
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
    <output
      {...stylex.attrs(styles.readout)}
      data-readout=""
      ref={(node: HTMLElement | null) => {
        props.surface.readout = node;
      }}
    />
    {props.duration === undefined ? null : (
      <>
        <button
          aria-checked={props.loop ? "true" : "false"}
          class={props.loop ? onButton : textButton}
          onclick={props.onLoop}
          role="switch"
          type="button"
        >
          <Icon icon={Repeat} /> Loop
        </button>
        <Length duration={props.duration} onDuration={props.onDuration} />
      </>
    )}
    {props.onFit ? (
      <button class={textButton} onclick={props.onFit} type="button">
        Fit
      </button>
    ) : null}
    <Status message={props.message} />
  </div>
);
