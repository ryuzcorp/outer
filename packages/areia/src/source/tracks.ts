/**
 * The timeline's data is the source itself. `readTracks` lists every StyleX
 * namespace with an `animationName` and every `Clip` and `Audio`; `writeTiming`
 * replaces single literals and leaves every other byte alone. Values it cannot
 * edit safely are locked.
 */
import type { JSXElement, Node, Span } from "oxc-parser";

import { AreiaError } from "../runtime/error.ts";
import {
  importedNames,
  jsxName,
  keyOf,
  lockReason,
  parseSource,
  readLiteral,
  sliceOf,
  styleNamespaces,
  tagOf,
  walk,
} from "./parse.ts";
import type { Literal, StyleNamespace } from "./parse.ts";

export interface Track {
  /** `styles.headline`, or `Clip#0` counting in source order. */
  readonly id: string;
  readonly kind: "animation" | "audio" | "clip";
  /** The keyframes, the clip's first child, or the audio file. */
  readonly label: string;
  readonly delay: number;
  /** Absent when a clip or sound has no end of its own. */
  readonly duration?: number;
  /** Animations only. */
  readonly easing?: string;
  /** Why the timing cannot be edited. Absent when it can. */
  readonly locked?: string;
  /** Where it is declared: a namespace's key, or an element's `<`. */
  readonly start: number;
}

export interface Timing {
  readonly delay?: number;
  readonly duration?: number;
  readonly easing?: string;
}

type Field = keyof Timing;

/** A literal in the source and how to write a new value in its style. */
interface Slot {
  readonly span: Span;
  readonly value: number | string;
  readonly write: (value: number | string) => string;
}

interface Found {
  readonly track: Track;
  readonly slots: ReadonlyMap<Field, Slot>;
  /** Where a field without a slot goes, and the text that adds it. */
  readonly insertAt: number;
  readonly insert: (field: Field, value: number | string) => string;
}

const STYLES = {
  delay: "animationDelay",
  duration: "animationDuration",
  easing: "animationTimingFunction",
} as const;

const ATTRIBUTES = { delay: "start", duration: "duration" } as const;

const TIME = /^(?<amount>[+-]?(?:\d+\.?\d*|\.\d+))(?<unit>ms|s)$/u;

const EASING =
  /^(?:ease|linear|ease-in|ease-out|ease-in-out|step-start|step-end|(?:cubic-bezier|steps|linear)\([\w\s,.%+-]*[\w%][\w\s,.%+-]*\))$/u;

/** Milliseconds, or null. StyleX itself reads a bare number as ms. */
const parseTime = ({ quote, text }: Literal): number | null => {
  if (quote === "") {
    return Number(text);
  }

  const { amount, unit } = TIME.exec(text)?.groups ?? {};

  return amount === undefined ? null : Number(amount) * (unit === "s" ? 1000 : 1);
};

/** Seconds stay seconds, bare numbers stay bare. */
const formatTime = (ms: number, { quote, text }: Literal): string => {
  if (quote === "") {
    return String(ms);
  }

  return text.endsWith("ms") ? `${ms}ms` : `${Number((ms / 1000).toFixed(6))}s`;
};

const msOf = (slots: ReadonlyMap<Field, Slot>, field: Field): number | undefined => {
  const slot = slots.get(field);

  return slot && Number(slot.value);
};

const styleSlot = (field: Field, node: Span, literal: Literal): Slot | null => {
  const { quote, text } = literal;

  const value = field === "easing" ? EASING.exec(text)?.[0] : parseTime(literal);

  return value === null || value === undefined
    ? null
    : {
        span: node,
        value,
        write: (next) =>
          quote + (field === "easing" ? next : formatTime(Number(next), literal)) + quote,
      };
};

/** The line break and indentation in front of `node`'s line. */
const lineBreakBefore = (source: string, node: Span): string => {
  const lineStart = source.lastIndexOf("\n", node.start) + 1;
  const indent = /^[ \t]*/u.exec(source.slice(lineStart))?.[0] ?? "";

  return (source.includes("\r\n") ? "\r\n" : "\n") + indent;
};

const readAnimation = (source: string, namespace: StyleNamespace): Found | null => {
  const values = new Map<string, Node>();

  for (const entry of namespace.value?.properties ?? []) {
    if (entry.type === "Property") {
      values.set(keyOf(source, entry.key), entry.value);
    }
  }

  const name = values.get("animationName");

  if (!name) {
    return null;
  }

  const slots = new Map<Field, Slot>();
  let locked: string | undefined;

  for (const field of ["delay", "duration", "easing"] as const) {
    const node = values.get(STYLES[field]);
    const literal = node && readLiteral(source, node);
    const slot = literal && styleSlot(field, node, literal);

    if (slot) {
      slots.set(field, slot);
    } else if (node) {
      locked ??= `${STYLES[field]} ${lockReason(node.type)}`;
    }
  }

  if (namespace.dynamic) {
    locked = "is a dynamic style function";
  } else if (namespace.spread) {
    locked = "spreads another object";
  } else if (name.type !== "Identifier") {
    locked = "animationName is not one keyframes variable";
  }

  const newLine = lineBreakBefore(source, name);

  return {
    insert: (field, value) =>
      `,${newLine}${STYLES[field]}: "${value}${field === "easing" ? "" : "ms"}"`,
    insertAt: name.end,
    slots,
    track: {
      delay: msOf(slots, "delay") ?? 0,
      duration: msOf(slots, "duration") ?? 0,
      easing: String(slots.get("easing")?.value ?? "ease"),
      id: namespace.id,
      kind: "animation",
      label: sliceOf(source, name),
      locked,
      start: namespace.keyStart,
    },
  };
};

/** The value of an attribute, inside its braces if it has any. */
const attributeValue = (element: JSXElement, name: string): Node | null => {
  const attribute = element.openingElement.attributes
    .filter((entry) => entry.type === "JSXAttribute")
    .find((entry) => jsxName(entry) === name);

  const value = attribute?.value ?? null;

  return value?.type === "JSXExpressionContainer" ? value.expression : value;
};

const readTimedElement = (
  source: string,
  element: JSXElement,
  kind: "audio" | "clip",
  id: string,
): Found => {
  const { attributes, end, selfClosing } = element.openingElement;
  const slots = new Map<Field, Slot>();

  let locked = attributes.some(({ type }) => type === "JSXSpreadAttribute")
    ? "spreads props"
    : undefined;

  for (const field of ["delay", "duration"] as const) {
    const node = attributeValue(element, ATTRIBUTES[field]);
    const literal = node && readLiteral(source, node);

    if (literal?.quote === "") {
      slots.set(field, {
        span: node ?? element,
        value: Number(literal.text),
        write: String,
      });
    } else if (node) {
      locked ??= `${ATTRIBUTES[field]} ${lockReason(node.type)}`;
    }
  }

  const src = attributeValue(element, "src");
  const child = element.children.find(({ type }) => type === "JSXElement");

  return {
    insert: (field, value) => (field === "easing" ? "" : ` ${ATTRIBUTES[field]}={${value}}`),
    insertAt: end - (selfClosing ? 2 : 1),
    slots,
    track: {
      delay: msOf(slots, "delay") ?? 0,
      duration: msOf(slots, "duration"),
      id,
      kind,
      label:
        (src && (readLiteral(source, src)?.text ?? sliceOf(source, src))) ??
        (child?.type === "JSXElement" ? tagOf(child) : null) ??
        id,
      locked,
      start: element.start,
    },
  };
};

const findTimedElements = (source: string, body: readonly Node[]): Found[] => {
  const { named } = importedNames(source, body, "areia");
  const elements: JSXElement[] = [];

  walk(body, (node) => {
    if (node.type === "JSXElement") {
      elements.push(node);
    }
  });

  const counts = { Audio: 0, Clip: 0 };

  return elements
    .toSorted((a, b) => a.start - b.start)
    .flatMap((element) => {
      const name = named.get(tagOf(element) ?? "");

      if (name !== "Audio" && name !== "Clip") {
        return [];
      }

      const id = `${name}#${counts[name]}`;
      counts[name] += 1;
      const kind = name === "Audio" ? "audio" : "clip";

      return [readTimedElement(source, element, kind, id)];
    });
};

const findTracks = (source: string): Found[] => {
  const body = parseSource(source);

  return [
    ...styleNamespaces(source, body)
      .map((namespace) => readAnimation(source, namespace))
      .filter((found) => found !== null),
    ...findTimedElements(source, body),
  ].toSorted((a, b) => a.track.start - b.track.start);
};

export const readTracks = (source: string): Track[] => findTracks(source).map(({ track }) => track);

const checkTiming = ({ delay = 0, duration = 0, easing }: Timing, { id, kind }: Track): void => {
  if (!Number.isFinite(delay)) {
    throw new AreiaError("VALUE_INVALID", `delay must be finite: ${delay}`);
  }

  if (!Number.isFinite(duration) || duration < 0) {
    throw new AreiaError("VALUE_INVALID", `duration must be finite and not negative: ${duration}`);
  }

  if (easing !== undefined && (kind !== "animation" || !EASING.test(easing))) {
    throw new AreiaError("VALUE_INVALID", `no easing for ${id}: ${easing}`);
  }
};

export const writeTiming = (source: string, id: string, timing: Timing): string => {
  const found = findTracks(source).find(({ track }) => track.id === id);

  if (!found || found.track.locked !== undefined) {
    throw new AreiaError(
      "EDIT_LOCKED",
      `${id} ${found?.track.locked ?? "is not a track in this file"}`,
    );
  }

  const { insert, insertAt, slots, track } = found;
  checkTiming(timing, track);

  const edits = (["delay", "duration", "easing"] as const).flatMap((field) => {
    const value = timing[field];

    if (value === undefined || value === track[field]) {
      return [];
    }

    const slot = slots.get(field);

    return slot
      ? [{ ...slot.span, text: slot.write(value) }]
      : [{ end: insertAt, start: insertAt, text: insert(field, value) }];
  });

  let result = source;

  // Last edit first, so earlier offsets stay valid.
  for (const { end, start, text } of edits.toReversed().toSorted((a, b) => b.start - a.start)) {
    result = result.slice(0, start) + text + result.slice(end);
  }

  return result;
};
