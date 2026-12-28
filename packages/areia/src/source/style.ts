import type { Node, ObjectProperty, ObjectPropertyKind, Span } from "oxc-parser";

/**
 * The inspector edits one StyleX property at a time. `readStyle` lists a
 * namespace's properties in order; `writeStyle` replaces only the addressed
 * literal. Condition objects surface their `default` branch as the property;
 * anything without a single plain value lists as locked.
 */
import { AreiaError } from "../runtime/error.ts";
import type { StyleNamespace } from "./parse.ts";
import {
  keyOf,
  lockReason,
  NUMBER,
  parseSource,
  readLiteral,
  sliceOf,
  styleNamespaces,
} from "./parse.ts";
import { editsOf, splice } from "./splice.ts";
import type { SourceChange } from "./splice.ts";
import { invalidCssReason } from "./styling.ts";

/** Escape a value for a JS string literal, keeping its quote style. */
const escapeJs = (value: string, quote: string): string => {
  const escaped = value
    .replaceAll("\\", "\\\\")
    .replaceAll(quote, `\\${quote}`)
    .replaceAll("\n", "\\n")
    .replaceAll("\r", "\\r")
    .replaceAll("\t", "\\t");

  return quote === "`" ? escaped.replaceAll("${", "\\${") : escaped;
};

export interface StyleValue {
  readonly property: string;
  /** Literal text without quotes, or the raw source when locked. */
  readonly value: string;
  /** Why the property cannot be edited. Absent when it can. */
  readonly locked?: string;
}

interface Entry {
  readonly value: StyleValue;
  /** The literal `writeStyle` replaces. */
  readonly node: Span;
  readonly quote: string;
}

/** Stylesheets parsed from recent sources, so reading one file reads it once. */
const parsed = new Map<string, readonly StyleNamespace[]>();

/** How many file texts the parsed stylesheet cache keeps. */
const PARSED_CACHE_SIZE = 8;

/** Every `stylex.create` namespace of `source`, parsed once per text. */
const namespacesOf = (source: string): readonly StyleNamespace[] => {
  const cached = parsed.get(source);

  if (cached !== undefined) {
    return cached;
  }

  const namespaces = styleNamespaces(source, parseSource(source));

  if (parsed.size >= PARSED_CACHE_SIZE) {
    const oldest = parsed.keys().next();

    if (!oldest.done) {
      parsed.delete(oldest.value);
    }
  }

  parsed.set(source, namespaces);

  return namespaces;
};

/** Anything but a single plain value: the raw source plus a reason. */
const lockedEntry = (source: string, property: string, node: Node, reason: string): Entry => ({
  node,
  quote: "",
  value: { locked: reason, property, value: sliceOf(source, node) },
});

/** Plain data properties; methods cannot hold style values. */
const isStyleProp = (entry: ObjectPropertyKind): entry is ObjectProperty =>
  entry.type === "Property" && entry.method === false;

const readEntry = (
  source: string,
  dynamic: boolean,
  spread: boolean,
  property: ObjectPropertyKind,
): Entry | null => {
  if (!isStyleProp(property)) {
    return null;
  }

  const name = keyOf(source, property.key);
  const { value } = property;

  if (dynamic) {
    return lockedEntry(source, name, value, "is a dynamic style function");
  }

  if (spread) {
    return lockedEntry(source, name, value, "spreads another object");
  }

  const literal = readLiteral(source, value);

  if (literal !== null) {
    return {
      node: value,
      quote: literal.quote,
      value: { property: name, value: literal.text },
    };
  }

  if (value.type === "ObjectExpression") {
    const fallback = value.properties.find(
      (entry): entry is ObjectProperty =>
        entry.type === "Property" && keyOf(source, entry.key) === "default",
    );

    const target = fallback?.value;

    if (target === undefined) {
      return lockedEntry(source, name, value, "has no default value");
    }

    const branch = readLiteral(source, target);

    if (branch !== null) {
      return {
        node: target,
        quote: branch.quote,
        value: { property: name, value: branch.text },
      };
    }

    return lockedEntry(source, name, value, lockReason(target.type));
  }

  return lockedEntry(source, name, value, lockReason(value.type));
};

const findEntries = (source: string, id: string): Entry[] => {
  const namespace = namespacesOf(source).find((entry) => entry.id === id);

  if (namespace === undefined) {
    throw new AreiaError("EDIT_LOCKED", `${id} is not a style in this file`);
  }

  const entries: Entry[] = [];

  for (const property of namespace.value?.properties ?? []) {
    const entry = readEntry(source, namespace.dynamic, namespace.spread, property);

    if (entry !== null) {
      entries.push(entry);
    }
  }

  return entries;
};

export const readStyle = (source: string, id: string): StyleValue[] =>
  findEntries(source, id).map((entry) => entry.value);

export const writeStyle = (
  source: string,
  id: string,
  property: string,
  value: string,
): SourceChange => {
  const reason = invalidCssReason(value);

  if (reason !== null) {
    throw new AreiaError("VALUE_INVALID", `${property} cannot be ${value} because ${reason}.`);
  }

  const entry = findEntries(source, id).find((candidate) => candidate.value.property === property);

  if (entry === undefined || entry.value.locked !== undefined) {
    throw new AreiaError(
      "EDIT_LOCKED",
      `${property} ${entry?.value.locked ?? `is not a style in ${id}`}`,
    );
  }

  // A number literal stays a number when the new value is numeric, otherwise it
  // becomes a quoted string; strings keep the quote style they were written in.
  let text: string;

  if (entry.quote === "") {
    text = NUMBER.test(value) ? value : `"${value}"`;
  } else {
    text = `${entry.quote}${escapeJs(value, entry.quote)}${entry.quote}`;
  }

  const splices = [{ end: entry.node.end, start: entry.node.start, text }];

  return { edits: editsOf(source, splices), source: splice(source, splices).source };
};
