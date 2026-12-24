/**
 * The small controls of the properties panel. The document owns every value
 * and the DOM owns the keystrokes: a field follows other people's edits and
 * never overwrites what is being typed.
 */

import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { input } from "coatx/input";
import { nativeSelect } from "coatx/native-select";
import { colors } from "coatx/tokens.stylex";
import { X } from "lucide";

import { ariaFlag } from "../aria.ts";
import { Icon } from "../icon.tsx";

const HEX = /^#[\da-f]{6}$/iu;

const styles = stylex.create({
  clear: {
    alignItems: "center",
    backgroundColor: "transparent",
    borderStyle: "none",
    borderWidth: 0,
    color: colors.mutedForeground,
    cursor: "pointer",
    display: "flex",
    flexShrink: 0,
    height: 28,
    padding: 0,
  },
  field: {
    alignItems: "center",
    columnGap: 8,
    display: "grid",
    gridTemplateColumns: "88px minmax(0, 1fr)",
  },
  label: {
    color: colors.mutedForeground,
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
  },
  locked: {
    color: colors.mutedForeground,
    fontSize: 12,
    margin: 0,
    overflowWrap: "anywhere",
  },
  swatch: {
    backgroundColor: "transparent",
    borderWidth: 0,
    flexShrink: 0,
    height: 28,
    padding: 0,
    width: 28,
  },
  value: { alignItems: "center", display: "flex", gap: 4, minWidth: 0 },
  wide: { minWidth: 0, width: "100%" },
});

const segment = button({ size: "xs", variant: "outline" });
const segmentOn = button({ size: "xs", variant: "default" });

/** Escape gives up what was typed: the field shows the document again. */
const revert = (value: string) => (event: KeyboardEvent) => {
  const field = event.currentTarget;

  if (event.key === "Escape" && field instanceof HTMLInputElement) {
    event.preventDefault();
    field.value = value;
    field.blur();
  }
};

/** The latest document value each mounted control represents. */
const known = new WeakMap<Element, string>();

/** Show `value` unless the person is typing in this field right now. */
export const follow =
  (value: string) =>
  (element: HTMLInputElement | HTMLSelectElement | HTMLTextAreaElement | null): void => {
    if (element !== null) {
      known.set(element, value);

      if (element !== document.activeElement && element.value !== value) {
        element.value = value;
      }
    }
  };

/**
 * A field someone else changed while the person was in it shows the document
 * again once it is left, after any commit of its own has landed.
 */
export const resync = (event: FocusEvent): void => {
  const element = event.currentTarget;

  if (element instanceof HTMLInputElement || element instanceof HTMLTextAreaElement) {
    queueMicrotask(() => {
      const latest = known.get(element);

      if (latest !== undefined && element !== document.activeElement) {
        element.value = latest;
      }
    });
  }
};

export const valueOf = (event: Event): string =>
  event.currentTarget instanceof HTMLInputElement ||
  event.currentTarget instanceof HTMLSelectElement ||
  event.currentTarget instanceof HTMLTextAreaElement
    ? event.currentTarget.value
    : "";

export interface FieldProps {
  readonly label: string;
  /** Empty when unset. */
  readonly value: string;
  /** Why it cannot be edited here. */
  readonly locked?: string;
  /** An empty value removes the setting. */
  readonly onChange: (value: string) => void;
  /** Names the field for tests and forms. */
  readonly name: string;
  readonly color?: boolean;
  /** The value cannot be removed, only replaced. */
  readonly required?: boolean;
}

const Locked = ({ reason }: { readonly reason: string }) => (
  <p {...stylex.attrs(styles.locked)}>Locked: this value {reason}. Change it in the code.</p>
);

export const Field = ({ label, value, locked, onChange, name, color, required }: FieldProps) => (
  <label {...stylex.attrs(styles.field)}>
    <span {...stylex.attrs(styles.label)} title={label}>
      {label}
    </span>
    {locked === undefined ? (
      <span {...stylex.attrs(styles.value)}>
        {color === true ? (
          <input
            {...stylex.attrs(styles.swatch)}
            aria-label={`${label}, pick a color`}
            onchange={(event: Event) => onChange(valueOf(event))}
            // A colour input cannot be empty; white reads as nothing chosen.
            ref={follow(HEX.test(value) ? value : "#ffffff")}
            type="color"
          />
        ) : null}
        <input
          {...stylex.attrs(styles.wide)}
          class={input({ size: "sm" })}
          name={name}
          onblur={resync}
          onchange={(event: Event) => onChange(valueOf(event).trim())}
          onkeydown={revert(value)}
          ref={follow(value)}
        />
        {value === "" || required === true ? null : (
          <button
            {...stylex.attrs(styles.clear)}
            aria-label={`Clear ${label.toLowerCase()}`}
            onclick={(event: MouseEvent) => {
              event.preventDefault();
              onChange("");
            }}
            type="button"
          >
            <Icon icon={X} />
          </button>
        )}
      </span>
    ) : (
      <Locked reason={locked} />
    )}
  </label>
);

export interface SelectProps {
  readonly label: string;
  readonly name: string;
  readonly value: string;
  readonly locked?: string;
  /** Value and visible name; unset is offered on its own. */
  readonly options: readonly (readonly [string, string])[];
  readonly onChange: (value: string) => void;
}

export const Select = ({ label, name, value, locked, options, onChange }: SelectProps) => (
  <label {...stylex.attrs(styles.field)}>
    <span {...stylex.attrs(styles.label)}>{label}</span>
    {locked === undefined ? (
      <select
        {...stylex.attrs(styles.wide)}
        class={nativeSelect({ size: "sm" })}
        name={name}
        onchange={(event: Event) => onChange(valueOf(event))}
        ref={(element: HTMLSelectElement | null) => {
          // Options render after the select, so the value waits for them.
          queueMicrotask(() => follow(value)(element));
        }}
      >
        <option value="">Not set</option>
        {options.map(([option, text]) => (
          <option key={option} value={option}>
            {text}
          </option>
        ))}
        {value === "" || options.some(([option]) => option === value) ? null : (
          <option value={value}>{value}</option>
        )}
      </select>
    ) : (
      <Locked reason={locked} />
    )}
  </label>
);

export interface SegmentsProps {
  readonly label: string;
  readonly value: string;
  readonly locked?: string;
  readonly options: readonly (readonly [string, string])[];
  /** The pressed choice clears the setting. */
  readonly onChange: (value: string) => void;
}

export const Segments = ({ label, value, locked, options, onChange }: SegmentsProps) => (
  <div {...stylex.attrs(styles.field)} aria-label={label} role="group">
    <span {...stylex.attrs(styles.label)}>{label}</span>
    {locked === undefined ? (
      <span {...stylex.attrs(styles.value)}>
        {options.map(([option, text]) => {
          const on = option === value;

          return (
            <button
              aria-pressed={ariaFlag(on)}
              class={on ? segmentOn : segment}
              data-value={option}
              key={option}
              onclick={() => onChange(on ? "" : option)}
              type="button"
            >
              {text}
            </button>
          );
        })}
      </span>
    ) : (
      <Locked reason={locked} />
    )}
  </div>
);
