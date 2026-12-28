/**
 * Several style properties of one element at once. The element gets a style
 * of its own, in the file's stylesheet, so the change never leaks to another
 * element; whatever it cannot change for sure it refuses.
 */
import type {
  CallExpression,
  Expression,
  JSXAttribute,
  JSXElement,
  Node,
  ObjectExpression,
  ObjectProperty,
  ObjectPropertyKind,
  SpreadElement,
} from "oxc-parser";

import { AreiaError } from "../runtime/error.ts";
import { bareAttrs, styleCalls } from "./elements.ts";
import { jsxName, keyOf, readLiteral, sliceOf } from "./parse.ts";
import {
  appendProperties,
  Declarations,
  objectText,
  propertyOf,
  referencesIn,
  sweep,
  usedBy,
} from "./sheet.ts";
import type { EditOptions, Sheet } from "./sheet.ts";
import { indentUnitOf, listRemoval, newlineOf, splice } from "./splice.ts";
import type { Splice } from "./splice.ts";
import type { StructureEdit } from "./structure.ts";
import { elementAt, isComponentTag, readTree, tagName } from "./tree.ts";
import type { Tree } from "./tree.ts";

const SIDES = ["Top", "Right", "Bottom", "Left"];

const sided = (name: string, part = ""): string[] => SIDES.map((side) => `${name}${side}${part}`);

/** What each shorthand sets besides itself. */
const SHORTHANDS = new Map<string, readonly string[]>(
  Object.entries({
    background: [
      "backgroundColor",
      "backgroundImage",
      "backgroundPosition",
      "backgroundRepeat",
      "backgroundSize",
    ],
    border: [
      "borderColor",
      "borderStyle",
      "borderWidth",
      ...SIDES.map((side) => `border${side}`),
      ...sided("border", "Color"),
      ...sided("border", "Style"),
      ...sided("border", "Width"),
    ],
    borderColor: sided("border", "Color"),
    borderRadius: [
      "borderBottomLeftRadius",
      "borderBottomRightRadius",
      "borderTopLeftRadius",
      "borderTopRightRadius",
    ],
    borderStyle: sided("border", "Style"),
    borderWidth: sided("border", "Width"),
    flex: ["flexBasis", "flexGrow", "flexShrink"],
    font: ["fontFamily", "fontSize", "fontStyle", "fontWeight", "lineHeight"],
    gap: ["columnGap", "rowGap"],
    inset: ["bottom", "left", "right", "top"],
    margin: ["marginBlock", "marginInline", ...sided("margin")],
    overflow: ["overflowX", "overflowY"],
    padding: ["paddingBlock", "paddingInline", ...sided("padding")],
    textDecoration: ["textDecorationColor", "textDecorationLine", "textDecorationStyle"],
  }),
);

/** Setting `short` sets `long` too. */
const covers = (short: string, long: string): boolean =>
  short === long || (SHORTHANDS.get(short)?.includes(long) ?? false);

/** A change to a property: the literal's source text, or null to remove it. */
export type Changes = ReadonlyMap<string, string | null>;

/** A style argument that names one plain object in the file's stylesheet. */
interface Entry {
  readonly argument: Node;
  readonly sheet: Sheet;
  readonly key: string;
  readonly object: ObjectExpression;
}

const entryOf = (
  tree: Tree,
  declarations: Declarations,
  argument: Node | undefined,
): Entry | null => {
  if (
    argument?.type !== "MemberExpression" ||
    argument.computed ||
    argument.object.type !== "Identifier" ||
    argument.property.type !== "Identifier"
  ) {
    return null;
  }

  const { name } = argument.object;
  const key = argument.property.name;
  const sheet = declarations.sheets.find((candidate) => candidate.name === name);
  const property = sheet && propertyOf(tree.source, sheet.object, key);
  const object = property?.value;

  return sheet &&
    declarations.isUsable(sheet) &&
    object?.type === "ObjectExpression" &&
    !object.properties.some(({ type }) => type === "SpreadElement")
    ? { argument, key, object, sheet }
    : null;
};

/** Read by this one argument only, so writing into it touches nothing else. */
const isOwn = (tree: Tree, { argument, sheet }: Entry): boolean => {
  const reference = sliceOf(tree.source, argument);

  const readers = tree.nodes.filter(
    (node) => node.type === "MemberExpression" && sliceOf(tree.source, node) === reference,
  );

  return (
    !sheet.exported && readers.length === 1 && !referencesIn(tree, tree.body).whole.has(sheet.name)
  );
};

const isCondition = ({ type }: Node): boolean =>
  type === "ConditionalExpression" || type === "LogicalExpression";

const propertiesOf = (object: ObjectExpression): ObjectProperty[] =>
  object.properties.filter(
    (property): property is ObjectProperty =>
      property.type === "Property" && property.method === false,
  );

/** Writes into an existing style object, keeping everything it does not set. */
const objectEdits = (
  tree: Tree,
  object: ObjectExpression,
  changes: Changes,
  used: Set<string>,
): Splice[] => {
  const { source } = tree;
  const splices: Splice[] = [];
  const removed = new Set<ObjectProperty | SpreadElement>();
  const added: string[] = [];

  const drop = (property: ObjectProperty): void => {
    removed.add(property);
    splices.push(listRemoval(source, property));
    addAll(used, usedBy(tree, property.value));
  };

  for (const [name, value] of changes) {
    const properties = propertiesOf(object);

    for (const property of properties) {
      const key = keyOf(source, property.key);

      // A shorthand would otherwise lose against the longhands it replaces.
      if (key !== name && covers(name, key) && !changes.has(key)) {
        drop(property);
      }
    }

    const matches = properties.filter((property) => keyOf(source, property.key) === name);
    const existing = matches.at(-1);

    if (value === null) {
      for (const property of matches) {
        drop(property);
      }
    } else if (existing === undefined) {
      added.push(`${name}: ${value}`);
    } else if (existing.shorthand) {
      addAll(used, usedBy(tree, existing.value));
      splices.push({ end: existing.end, start: existing.start, text: `${name}: ${value}` });
    } else {
      const fallback =
        existing.value.type === "ObjectExpression"
          ? propertyOf(source, existing.value, "default")
          : undefined;

      // Conditions like `:hover` stay; the plain value is their default.
      const target: Expression = fallback?.value ?? existing.value;

      if (sliceOf(source, target) !== value) {
        addAll(used, usedBy(tree, target));
        splices.push({ end: target.end, start: target.start, text: value });
      }
    }
  }

  return added.length === 0
    ? splices
    : [...splices, ...appendProperties(source, object, () => added, removed)];
};

const addAll = (into: Set<string>, values: Iterable<string>): void => {
  for (const value of values) {
    into.add(value);
  }
};

const styleAttribute = (element: JSXElement): JSXAttribute | undefined =>
  element.openingElement.attributes
    .filter((attribute) => attribute.type === "JSXAttribute")
    .find((attribute) => jsxName(attribute) === "style");

/** What changes take from an element's inline style. */
interface Inline {
  /** Declarations that go into the stylesheet with the changes. */
  readonly moved: Changes;
  readonly splices: readonly Splice[];
}

/**
 * Inline styles beat stylesheet ones, so an inline declaration in the way
 * moves into the style. One computed in code is refused.
 */
const takeInline = ({ source }: Tree, element: JSXElement, changes: Changes): Inline => {
  const moved = new Map<string, string | null>();
  const attribute = styleAttribute(element);

  if (!attribute) {
    return { moved, splices: [] };
  }

  const value = attribute.value?.type === "JSXExpressionContainer" && attribute.value.expression;

  if (!value || value.type !== "ObjectExpression") {
    throw new AreiaError("EDIT_LOCKED", "This element sets its style in code, so change it there.");
  }

  const taken: ObjectPropertyKind[] = [];

  for (const property of value.properties) {
    if (property.type !== "Property") {
      throw new AreiaError(
        "EDIT_LOCKED",
        "This element sets its style in code, so change it there.",
      );
    }

    const name = keyOf(source, property.key);
    const names = [...changes.keys()];

    if (names.every((change) => !covers(change, name) && !covers(name, change))) {
      continue;
    }

    const literal = readLiteral(source, property.value);

    if (literal === null) {
      throw new AreiaError(
        "EDIT_LOCKED",
        `${name} is set in code on this element, so change it there.`,
      );
    }

    // What a change replaces outright just goes; a shorthand moves along.
    if (names.every((change) => !covers(change, name))) {
      moved.set(name, literal.quote === "" ? literal.text : `"${literal.text}"`);
    }

    taken.push(property);
  }

  if (taken.length === value.properties.length && taken.length > 0) {
    const space = /\s*$/u.exec(source.slice(0, attribute.start))?.[0].length ?? 0;

    return { moved, splices: [{ end: attribute.end, start: attribute.start - space, text: "" }] };
  }

  return { moved, splices: taken.map((property) => listRemoval(source, property)) };
};

/**
 * Where an element's new style argument goes: its StyleX spread, or a new one.
 * In a spread, the argument it follows (or the closing bracket) is written
 * again with it. Two people adding one at once then rewrite the same text, so
 * the room keeps one and says so, instead of letting one override the other.
 */
const addArgument = (
  source: string,
  element: JSXElement,
  call: CallExpression | undefined,
  declarations: Declarations,
  reference: string,
): Splice => {
  if (!call) {
    const at = element.openingElement.name.end;

    return { end: at, start: at, text: ` {...${declarations.callee("attrs")}(${reference})}` };
  }

  const last = call.arguments.at(-1);
  const kept = last ?? { end: call.end, start: call.end - 1 };
  const text = sliceOf(source, kept);

  return {
    end: kept.end,
    start: kept.start,
    text: last ? `${text}, ${reference}` : `${reference}${text}`,
  };
};

/** A base name for an element's new style. */
const styleName = (tag: string): string => {
  if (tag === "div") {
    return "box";
  }

  return tag === "p" ? "text" : tag.replaceAll(/[^A-Za-z0-9]/gu, "");
};

const restyleTarget = (tree: Tree, start: number): JSXElement => {
  const element = elementAt(tree, start);
  const tag = tagName(tree, element);

  if (isComponentTag(tag)) {
    throw new AreiaError("EDIT_LOCKED", `${tag} is a component, so style it where it is defined.`);
  }

  return element;
};

/** Apply `changes` to the element's own style, making one when it has none. */
export const restyle = (
  tree: Tree,
  element: JSXElement,
  declarations: Declarations,
  changes: Changes,
): StructureEdit => {
  const { source } = tree;
  const call = styleCalls(source, bareAttrs(tree.body), element).at(-1);
  const argumentsList: readonly Node[] = call?.arguments ?? [];
  const inline = takeInline(tree, element, changes);
  const last = argumentsList.findLast((argument) => !isCondition(argument));
  const base = entryOf(tree, declarations, last);
  const own = base && isOwn(tree, base) ? base : null;

  /** Another argument may set `name`, so removing it takes a `null`. */
  const setElsewhere = (name: string): boolean =>
    argumentsList.some((argument) => {
      if (argument === base?.argument) {
        return false;
      }

      const entry = entryOf(tree, declarations, argument);

      return (
        entry === null ||
        propertiesOf(entry.object).some((property) => {
          const key = keyOf(source, property.key);

          return covers(name, key) || covers(key, name);
        })
      );
    });

  const written = new Map(inline.moved);

  for (const [name, value] of changes) {
    written.set(name, value === null && setElsewhere(name) ? "null" : value);
  }

  const used = new Set<string>();
  const splices = [...inline.splices];

  if (own) {
    splices.push(...objectEdits(tree, own.object, written, used));
  } else if (base) {
    const edits = objectEdits(tree, base.object, written, new Set());

    if (edits.length > 0) {
      const spliced = splice(source, edits);
      const copy = spliced.source.slice(base.object.start, spliced.at(base.object.end));
      const reference = declarations.addStyle(base.key, () => copy, base.sheet);
      splices.push({ end: base.argument.end, start: base.argument.start, text: reference });
    }
  } else {
    const entries = [...written].flatMap(([name, value]) =>
      value === null ? [] : [[name, value] as const],
    );

    if (entries.length > 0) {
      const reference = declarations.addStyle(styleName(tagName(tree, element)), (indent) =>
        objectText(entries, indent, indentUnitOf(source), newlineOf(source)),
      );

      splices.push(addArgument(source, element, call, declarations, reference));
    }
  }

  return swept(source, element, splices, declarations, used);
};

/** The element's new styles written, and what they no longer use removed. */
const swept = (
  source: string,
  element: JSXElement,
  splices: readonly Splice[],
  declarations: Declarations,
  used: ReadonlySet<string>,
): StructureEdit => {
  if (splices.length === 0) {
    return { edits: [], source, start: element.start };
  }

  const all = [...splices, ...declarations.splices()];
  const { at, edits, source: result } = sweep(source, all, used, element.start);

  return { edits, source: result, start: at };
};

const PROPERTY = /^[A-Za-z][A-Za-z0-9]*$/u;

/** Quotes, escapes and line breaks that cannot sit inside a plain style literal. */
const UNWRITABLE = /["'\\`\n\r\f\0]|\$\{/u;

/** CSS delimiters that end a declaration or break out of a rule block. */
const RULE_BREAK = /[;{}]/u;

/** Why a string cannot be written as a plain CSS value, or null when it is safe. */
export const invalidCssReason = (text: string): string | null => {
  // StyleX cannot compile a declaration with no value.
  if (text.trim() === "") {
    return "it is empty";
  }

  if (UNWRITABLE.test(text)) {
    return "it contains a quote, backslash or line break";
  }

  if (RULE_BREAK.test(text)) {
    return "it contains a character that ends a style rule";
  }

  if (text.includes("/*") || text.includes("*/") || text.includes("<!--") || text.includes("-->")) {
    return "it contains a CSS comment marker";
  }

  const stack: string[] = [];

  for (const ch of text) {
    if (ch === "(") {
      stack.push(")");
    } else if (ch === "[") {
      stack.push("]");
    } else if ((ch === ")" || ch === "]") && stack.pop() !== ch) {
      return "it has an unmatched bracket";
    }
  }

  return stack.length === 0 ? null : "it has an unclosed bracket";
};

const literalOf = (name: string, value: string | number | null): string | null => {
  if (!PROPERTY.test(name)) {
    throw new AreiaError("VALUE_INVALID", `${JSON.stringify(name)} is not a style property.`);
  }

  if (value === null) {
    return null;
  }

  if (Number.isFinite(value)) {
    return String(value);
  }

  // Only a string equals its own text; NaN and Infinity do not.
  const text = String(value);

  if (value !== text) {
    throw new AreiaError(
      "VALUE_INVALID",
      `${name} cannot be ${text}. Use a number or a plain value without quotes.`,
    );
  }

  // A blank value says no more than a missing one.
  if (text.trim() === "") {
    return null;
  }

  const reason = invalidCssReason(text);

  if (reason !== null) {
    throw new AreiaError("VALUE_INVALID", `${name} cannot be ${text} because ${reason}.`);
  }

  return `"${text}"`;
};

/**
 * Set several properties of the element at `start`; null or a blank removes one. It gets
 * a style of its own when it has none, or when its style is shared.
 */
export const setStyles = (
  source: string,
  start: number,
  values: Readonly<Record<string, string | number | null>>,
  options?: EditOptions,
): StructureEdit => {
  const changes = new Map(
    Object.entries(values).map(([name, value]) => [name, literalOf(name, value)]),
  );

  const tree = readTree(source);

  return restyle(tree, restyleTarget(tree, start), new Declarations(tree, options?.tag), changes);
};

export type AnimationPreset = "fade" | "pulse" | "rise" | "slide" | "spin" | "zoom";

interface Preset {
  /** The keyframes' variable name. */
  readonly name: string;
  /** Each keyframe and its declarations. */
  readonly frames: readonly (readonly [string, string])[];
  readonly duration: string;
  readonly easing: string;
  readonly loops: boolean;
}

const PRESETS: Readonly<Record<AnimationPreset, Preset>> = {
  fade: {
    duration: "0.6s",
    easing: "ease-out",
    frames: [
      ["from", "{ opacity: 0 }"],
      ["to", "{ opacity: 1 }"],
    ],
    loops: false,
    name: "fadeIn",
  },
  pulse: {
    duration: "2s",
    easing: "ease-in-out",
    frames: [
      ['"0%"', '{ transform: "scale(1)" }'],
      ['"50%"', '{ transform: "scale(1.06)" }'],
      ['"100%"', '{ transform: "scale(1)" }'],
    ],
    loops: true,
    name: "pulse",
  },
  rise: {
    duration: "0.6s",
    easing: "ease-out",
    frames: [
      ["from", '{ opacity: 0, transform: "translateY(32px)" }'],
      ["to", '{ opacity: 1, transform: "translateY(0)" }'],
    ],
    loops: false,
    name: "rise",
  },
  slide: {
    duration: "0.6s",
    easing: "ease-out",
    frames: [
      ["from", '{ opacity: 0, transform: "translateX(-48px)" }'],
      ["to", '{ opacity: 1, transform: "translateX(0)" }'],
    ],
    loops: false,
    name: "slideIn",
  },
  spin: {
    duration: "4s",
    easing: "linear",
    frames: [
      ["from", '{ transform: "rotate(0deg)" }'],
      ["to", '{ transform: "rotate(360deg)" }'],
    ],
    loops: true,
    name: "spin",
  },
  zoom: {
    duration: "0.5s",
    easing: "ease-out",
    frames: [
      ["from", '{ opacity: 0, transform: "scale(0.9)" }'],
      ["to", '{ opacity: 1, transform: "scale(1)" }'],
    ],
    loops: false,
    name: "zoomIn",
  },
};

const ANIMATION = [
  "animationDelay",
  "animationDuration",
  "animationFillMode",
  "animationIterationCount",
  "animationName",
  "animationTimingFunction",
];

/**
 * Take the animation out of every style of the file's that animates this
 * element, copying the ones others use.
 */
const stopAnimation = (tree: Tree, element: JSXElement, tag?: string): StructureEdit => {
  const { source } = tree;
  const declarations = new Declarations(tree, tag);
  const call = styleCalls(source, bareAttrs(tree.body), element).at(-1);
  const inline = takeInline(tree, element, new Map(ANIMATION.map((name) => [name, null])));
  const splices = [...inline.splices];
  const used = new Set<string>();

  for (const argument of call?.arguments ?? []) {
    const style = argument.type === "LogicalExpression" ? argument.right : argument;
    const entry = entryOf(tree, declarations, style);

    if (!entry || !propertyOf(source, entry.object, "animationName")) {
      continue;
    }

    const removal = new Map(ANIMATION.map((name) => [name, null]));

    if (isOwn(tree, entry)) {
      splices.push(...objectEdits(tree, entry.object, removal, used));
      continue;
    }

    const spliced = splice(source, objectEdits(tree, entry.object, removal, new Set()));
    const copy = spliced.source.slice(entry.object.start, spliced.at(entry.object.end));
    const reference = declarations.addStyle(entry.key, () => copy, entry.sheet);
    splices.push({ end: style.end, start: style.start, text: reference });
  }

  return swept(source, element, splices, declarations, used);
};

/** Give the element at `start` a preset animation; null stops its animation. */
export const animate = (
  source: string,
  start: number,
  preset: AnimationPreset | null,
  options?: EditOptions,
): StructureEdit => {
  const tree = readTree(source);
  const element = restyleTarget(tree, start);

  if (preset === null) {
    return stopAnimation(tree, element, options?.tag);
  }

  const { duration, easing, frames, loops, name } = PRESETS[preset];
  const declarations = new Declarations(tree, options?.tag);
  const unit = indentUnitOf(source);
  const keyframes = declarations.keyframes(name, objectText(frames, "", unit, "\n"));

  return restyle(
    tree,
    element,
    declarations,
    new Map([
      ["animationDelay", '"0s"'],
      ["animationDuration", `"${duration}"`],
      ["animationFillMode", '"both"'],
      ["animationIterationCount", loops ? '"infinite"' : "1"],
      ["animationName", keyframes],
      ["animationTimingFunction", `"${easing}"`],
    ]),
  );
};
