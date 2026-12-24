/**
 * The side of the timeline: the selected bar's numbers and easing, and the
 * ready-made animations for an element.
 */
import * as stylex from "@stylexjs/stylex";
import type { AnimationPreset, Timing } from "areia/source";
import { button } from "coatx/button";
import { input } from "coatx/input";
import { colors } from "coatx/tokens.stylex";

import { easingCurve } from "./model.ts";
import type { Curve, Row } from "./model.ts";

const EASINGS: readonly (readonly [string, string])[] = [
  ["linear", "Linear"],
  ["ease", "Ease"],
  ["ease-in", "Ease in"],
  ["ease-out", "Ease out"],
  ["ease-in-out", "Ease in and out"],
  ["cubic-bezier(0.34, 1.56, 0.64, 1)", "Overshoot"],
];

const PRESETS: readonly (readonly [AnimationPreset, string])[] = [
  ["fade", "Fade"],
  ["rise", "Rise"],
  ["slide", "Slide"],
  ["zoom", "Zoom"],
  ["spin", "Spin"],
  ["pulse", "Pulse"],
];

const styles = stylex.create({
  curve: { color: colors.primary, flexShrink: 0 },
  curveGrid: { stroke: colors.border },
  detail: {
    color: colors.mutedForeground,
    margin: 0,
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
  },
  easing: { alignItems: "center", display: "flex", gap: 8 },
  field: {
    color: colors.mutedForeground,
    display: "flex",
    flexDirection: "column",
    gap: 4,
    minWidth: 0,
  },
  heading: {
    fontSize: 13,
    fontWeight: 600,
    margin: 0,
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
  },
  note: { color: colors.mutedForeground, lineHeight: 1.5, margin: 0 },
  pair: { display: "grid", gap: 8, gridTemplateColumns: "1fr 1fr" },
  points: { display: "grid", gap: 6, gridTemplateColumns: "1fr 1fr" },
  inline: { alignItems: "center", flexDirection: "row", gap: 6 },
  presets: { display: "flex", flexWrap: "wrap", gap: 4 },
  section: {
    display: "flex",
    flexBasis: 190,
    flexDirection: "column",
    flexGrow: 1,
    gap: 8,
    minWidth: 0,
  },
});

const presetButton = button({ size: "sm", variant: "outline" });
const removeButton = button({ size: "sm", variant: "ghost" });
const field = input({ size: "sm" });

/** The field follows the document but never overwrites what is being typed. */
const liveValue =
  (value: string) =>
  (element: HTMLInputElement | HTMLSelectElement | null): void => {
    if (element !== null && element.dataset["typing"] === undefined && element.value !== value) {
      element.value = value;
    }
  };

const typed = (event: Event, typing: boolean): void => {
  const { currentTarget } = event;

  if (currentTarget instanceof HTMLInputElement) {
    if (typing) {
      currentTarget.dataset["typing"] = "";
    } else {
      delete currentTarget.dataset["typing"];
    }
  }
};

interface NumberFieldProps {
  /** Label beside the field instead of above it. */
  readonly inline?: boolean;
  readonly label: string;
  readonly name: string;
  readonly max?: number;
  readonly min?: number;
  /** False when refused: the field goes back to what it showed. */
  readonly onCommit: (value: number) => boolean;
  readonly placeholder?: string;
  readonly shiftStep?: number;
  readonly step: number;
  readonly value: number | undefined;
}

export const NumberField = (props: NumberFieldProps) => {
  const shown = props.value === undefined ? "" : String(Number(props.value.toFixed(3)));

  return (
    <label {...stylex.attrs(styles.field, props.inline === true && styles.inline)}>
      {props.label}
      <input
        class={field}
        max={props.max}
        min={props.min}
        name={props.name}
        onblur={(event: Event) => typed(event, false)}
        onchange={(event: Event) => {
          const element = event.currentTarget;
          typed(event, false);

          if (!(element instanceof HTMLInputElement)) {
            return;
          }

          const value = element.value.trim() === "" ? Number.NaN : Number(element.value);

          const inside = value >= (props.min ?? -Infinity) && value <= (props.max ?? Infinity);

          if (!inside || !props.onCommit(value)) {
            element.value = shown;
          }
        }}
        oninput={(event: Event) => typed(event, true)}
        onkeydown={(event: KeyboardEvent) => {
          if (event.key !== "ArrowUp" && event.key !== "ArrowDown") {
            return;
          }

          const element = event.currentTarget;

          if (!(element instanceof HTMLInputElement)) {
            return;
          }

          event.preventDefault();
          const direction = event.key === "ArrowUp" ? 1 : -1;
          const delta = event.shiftKey ? (props.shiftStep ?? props.step * 10) : props.step;
          const raw = element.value.trim();
          const parsed = raw === "" ? (props.value ?? props.min ?? 0) : Number(raw);
          const base = Number.isFinite(parsed) ? parsed : (props.value ?? props.min ?? 0);
          const unclamped = Number((base + direction * delta).toFixed(4));
          const next = Math.min(props.max ?? Infinity, Math.max(props.min ?? -Infinity, unclamped));
          const formatted = String(Number(next.toFixed(3)));

          if (props.onCommit(next)) {
            delete element.dataset["typing"];
            element.value = formatted;
          } else {
            element.value = shown;
          }
        }}
        placeholder={props.placeholder}
        ref={liveValue(shown)}
        // Accept any number within [min, max]; arrow keys handle stepping from the current value.
        step="any"
        type="number"
      />
    </label>
  );
};

/** The easing drawn as progress over time. */
const CurvePicture = ({ points }: { readonly points: Curve }) => {
  const [x1, y1, x2, y2] = points;

  return (
    <svg
      {...stylex.attrs(styles.curve)}
      aria-hidden="true"
      fill="none"
      height="56"
      viewBox="-4 -14 48 68"
      width="40"
    >
      <path {...stylex.attrs(styles.curveGrid)} d="M0 0H40M0 40H40" />
      <path
        d={`M0 40C${String(x1 * 40)} ${String(40 - y1 * 40)} ${String(x2 * 40)} ${String(40 - y2 * 40)} 40 0`}
        stroke="currentColor"
        stroke-linecap="round"
        stroke-width="2"
      />
    </svg>
  );
};

const Easing = ({
  easing,
  onChange,
}: {
  readonly easing: string;
  readonly onChange: (easing: string) => boolean;
}) => {
  const points = easingCurve(easing);
  let choice = points ? "custom" : "other";

  if (EASINGS.some(([value]) => value === easing)) {
    choice = easing;
  }

  const setPoint = (index: number, value: number): boolean =>
    points !== null && onChange(`cubic-bezier(${points.with(index, value).join(", ")})`);

  return (
    <div {...stylex.attrs(styles.section)}>
      <div {...stylex.attrs(styles.easing)}>
        <label {...stylex.attrs(styles.field)} style={{ flexGrow: 1 }}>
          Easing
          <select
            class={field}
            name="easing"
            onchange={(event: Event) => {
              const element = event.currentTarget;

              if (!(element instanceof HTMLSelectElement)) {
                return;
              }

              // A custom curve starts from the one in place.
              const start = (points ?? easingCurve("ease") ?? []).join(", ");
              const next = element.value === "custom" ? `cubic-bezier(${start})` : element.value;

              if (!onChange(next)) {
                element.value = choice;
              }
            }}
            ref={(element: HTMLSelectElement | null) => {
              // After its options are in place.
              queueMicrotask(() => liveValue(choice)(element));
            }}
          >
            {EASINGS.map(([value, label]) => (
              <option key={value} value={value}>
                {label}
              </option>
            ))}
            <option value="custom">Custom curve</option>
            {choice === "other" ? <option value="other">{easing}</option> : null}
          </select>
        </label>
        {points ? <CurvePicture points={points} /> : null}
      </div>
      {choice === "custom" && points ? (
        <div {...stylex.attrs(styles.points)}>
          {["x1", "y1", "x2", "y2"].map((name, index) => (
            <NumberField
              inline
              key={name}
              label={name}
              max={name.startsWith("x") ? 1 : undefined}
              min={name.startsWith("x") ? 0 : undefined}
              name={name}
              onCommit={(value) => setPoint(index, value)}
              step={0.05}
              value={points[index]}
            />
          ))}
        </div>
      ) : null}
    </div>
  );
};

/** A lock reason as a clause: some arrive without their subject. */
const because = ({ kind, locked = "" }: Row): string => {
  if (!/^(?:is|spreads)\b/u.test(locked)) {
    return locked;
  }

  return `${kind === "animation" ? "its style" : "the element"} ${locked}`;
};

export const RowFields = ({
  onOpen,
  onTiming,
  row,
}: {
  /** A field took the focus: what it commits is meant for the bar as it is now. */
  readonly onOpen: () => void;
  readonly onTiming: (timing: Timing) => boolean;
  readonly row: Row;
}) => (
  <section {...stylex.attrs(styles.section)} aria-label="Selected bar" onfocusin={onOpen}>
    <div>
      <h3 {...stylex.attrs(styles.heading)} title={row.name}>
        {row.name}
      </h3>
      <p {...stylex.attrs(styles.detail)} title={`${row.detail} in ${row.file}`}>
        {row.detail} · {row.file}
      </p>
    </div>
    {row.locked === undefined ? (
      <>
        <div {...stylex.attrs(styles.pair)}>
          <NumberField
            label="Delay (s)"
            min={Math.min(0, row.delay / 1000)}
            name="delay"
            onCommit={(value) => onTiming({ delay: Math.round(value * 1000) })}
            step={0.1}
            value={row.delay / 1000}
          />
          <NumberField
            label="Duration (s)"
            min={0.01}
            name="duration"
            onCommit={(value) => onTiming({ duration: Math.round(value * 1000) })}
            placeholder="to the end"
            step={0.1}
            value={row.duration === undefined ? undefined : row.duration / 1000}
          />
        </div>
        {row.kind === "animation" ? (
          <Easing easing={row.easing ?? "ease"} onChange={(easing) => onTiming({ easing })} />
        ) : null}
      </>
    ) : (
      <p {...stylex.attrs(styles.note)} data-locked="">
        Change this in the code: {because(row)}.
      </p>
    )}
  </section>
);

export const Presets = ({
  name,
  onPick,
  removable,
}: {
  readonly name: string;
  /** Null removes the animation. */
  readonly onPick: (preset: AnimationPreset | null) => void;
  readonly removable: boolean;
}) => (
  <section {...stylex.attrs(styles.section)} aria-label="Animations">
    <h3 {...stylex.attrs(styles.heading)} title={name}>
      Animate {name}
    </h3>
    <div {...stylex.attrs(styles.presets)}>
      {PRESETS.map(([preset, label]) => (
        <button class={presetButton} key={preset} onclick={() => onPick(preset)} type="button">
          {label}
        </button>
      ))}
      {removable ? (
        <button class={removeButton} onclick={() => onPick(null)} type="button">
          Remove animation
        </button>
      ) : null}
    </div>
  </section>
);
