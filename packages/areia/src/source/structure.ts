/**
 * The layers list and the edits of the element tree: insert, move, duplicate
 * and remove. Every edit is a text change of the same file that still parses
 * and compiles, or a refusal with a sentence a person can act on.
 */
import type { JSXElement, MemberExpression, Node, Span } from "oxc-parser";

import { AreiaError } from "../runtime/error.ts";
import { bareAttrs, spreadStyles } from "./elements.ts";
import { childNodes, importedNames, isStringLiteral, jsxName, sliceOf, walk } from "./parse.ts";
import { Declarations, objectText, propertyOf, sweep, usedBy } from "./sheet.ts";
import type { EditOptions } from "./sheet.ts";
import {
  editsOf,
  endsLine,
  indentOf,
  indentUnitOf,
  lineStartOf,
  newlineOf,
  reindent,
  removal,
  splice,
  startsLine,
} from "./splice.ts";
import type { SourceChange, Splice } from "./splice.ts";
import { decode } from "./text.ts";
import {
  anchorOf,
  elementAt,
  isComponentTag,
  isContent,
  isFunction,
  isRepeated,
  lockOf,
  LOCKS,
  readTree,
  tagName,
} from "./tree.ts";
import type { Tree } from "./tree.ts";

/** One JSX element as the layers list shows it. */
export interface Layer {
  /** Offset of `<`, the same as `SourceElement.start`. */
  readonly start: number;
  readonly end: number;
  readonly tag: string;
  /** Capitalised: defined elsewhere. */
  readonly component: boolean;
  /** Short own text, else the tag. */
  readonly label: string;
  readonly styles: readonly string[];
  /** Inside `.map()`: one element, several copies. */
  readonly repeated: boolean;
  /** Why it cannot be moved or removed. */
  readonly locked?: string;
  readonly children: readonly Layer[];
}

/** `inside` is as the last child. */
export type Place = "after" | "before" | "inside";

export type ElementKind =
  | "box"
  | "button"
  | "circle"
  | "column"
  | "heading"
  | "line"
  | "link"
  | "row"
  | "text";

/** A change of the source, plus where the affected element now starts; null when gone. */
export interface StructureEdit extends SourceChange {
  readonly start: number | null;
}

const LABEL_LENGTH = 40;

/** The outermost elements in `node`, in source order. */
export const topElements = (node: Node): JSXElement[] =>
  node.type === "JSXElement" ? [node] : childNodes(node).flatMap(topElements);

/** What a component function returns, not counting functions inside it. */
const returned = (node: Node): Node[] => {
  if (node.type === "ReturnStatement") {
    return node.argument ? [node.argument] : [];
  }

  return isFunction(node) ? [] : childNodes(node).flatMap(returned);
};

/** The values the default export's component renders. */
const defaultRender = ({ body }: Tree): Node[] => {
  const statement = body.find((candidate) => candidate.type === "ExportDefaultDeclaration");

  if (statement?.type !== "ExportDefaultDeclaration") {
    return [];
  }

  const component: Node = statement.declaration;

  return renderedBy(component.type === "Identifier" ? declaredAs(body, component.name) : component);
};

/** What the top-level `name` of a module is: a function or its value. */
export const declaredAs = (body: Tree["body"], name: string): Node | undefined =>
  body
    .flatMap((candidate): (Node | null | undefined)[] => {
      const declaration =
        candidate.type === "ExportNamedDeclaration" ? candidate.declaration : candidate;

      if (declaration?.type === "FunctionDeclaration") {
        return declaration.id?.name === name ? [declaration] : [];
      }

      return declaration?.type === "VariableDeclaration"
        ? declaration.declarations
            .filter(({ id }) => id.type === "Identifier" && id.name === name)
            .map(({ init }) => init)
        : [];
    })
    .find((found) => found !== null && found !== undefined) ?? undefined;

/** What a component renders: its return values, as nodes. */
export const renderedBy = (component: Node | undefined): Node[] => {
  if (!component) {
    return [];
  }

  // A component built by calls renders through the functions passed to them.
  if (component.type === "CallExpression") {
    return childNodes(component).flatMap((child) =>
      isFunction(child) && child.body ? rendered(child.body) : [],
    );
  }

  return isFunction(component) && component.body ? rendered(component.body) : [];
};

/** An arrow's expression body is what it renders; a block returns it. */
const rendered = (body: Node): Node[] => (body.type === "BlockStatement" ? returned(body) : [body]);

const labelOf = (tree: Tree, element: JSXElement, tag: string): string => {
  const text = element.children
    .map((child) => {
      if (child.type === "JSXText") {
        const raw = sliceOf(tree.source, child);

        return decode(raw) ?? raw;
      }

      return child.type === "JSXExpressionContainer" &&
        child.expression.type !== "JSXEmptyExpression" &&
        isStringLiteral(tree.source, child.expression)
        ? child.expression.value
        : "";
    })
    .join(" ")
    .replaceAll(/\s+/gu, " ")
    .trim();

  if (text === "") {
    return tag;
  }

  const characters = [...text];

  return characters.length > LABEL_LENGTH
    ? `${characters
        .slice(0, LABEL_LENGTH - 1)
        .join("")
        .trimEnd()}…`
    : text;
};

/** The default export's element tree, as the layers list shows it. */
export const readLayers = (source: string): Layer[] => {
  const tree = readTree(source);
  const bare = bareAttrs(source, tree.body);

  const layerOf = (element: JSXElement): Layer => {
    const tag = tagName(tree, element);

    return {
      children: element.children.flatMap(topElements).map(layerOf),
      component: isComponentTag(tag),
      end: element.end,
      label: labelOf(tree, element, tag),
      locked: lockOf(tree, element),
      repeated: isRepeated(tree, element),
      start: element.start,
      styles: spreadStyles(source, bare, element),
      tag,
    };
  };

  return defaultRender(tree)
    .flatMap(topElements)
    .toSorted((a, b) => a.start - b.start)
    .map(layerOf);
};

interface Kind {
  readonly tag: string;
  readonly attributes: string;
  /** Null for an element without content. */
  readonly content: string | null;
  readonly style: readonly (readonly [string, string])[];
}

/**
 * An empty box, row or column draws its edge, so it stays visible on white and
 * inside another one with the same fill.
 */
const EDGE = [
  ["borderColor", '"#cbd5e1"'],
  ["borderStyle", '"solid"'],
  ["borderWidth", "1"],
] as const;

const KINDS: Readonly<Record<ElementKind, Kind>> = {
  box: {
    attributes: "",
    content: null,
    style: [
      ["backgroundColor", '"#f1f5f9"'],
      ...EDGE,
      ["borderRadius", "12"],
      ["color", '"#0f172a"'],
      ["minHeight", "120"],
      // Empty, it has no width of its own to keep beside others in a row.
      ["minWidth", "120"],
      ["padding", "24"],
    ],
    tag: "div",
  },
  button: {
    attributes: ' type="button"',
    content: "Button",
    style: [
      ["backgroundColor", '"#14b8a6"'],
      ["borderRadius", "8"],
      ["borderStyle", '"none"'],
      ["color", '"#0f172a"'],
      ["cursor", '"pointer"'],
      ["fontFamily", '"inherit"'],
      ["fontSize", "16"],
      ["fontWeight", "600"],
      ["padding", '"12px 24px"'],
    ],
    tag: "button",
  },
  circle: {
    attributes: "",
    content: null,
    style: [
      ["backgroundColor", '"#f59e0b"'],
      ["borderRadius", '"50%"'],
      ["flexShrink", "0"],
      ["height", "120"],
      ["width", "120"],
    ],
    tag: "div",
  },
  column: {
    attributes: "",
    content: null,
    style: [
      ["backgroundColor", '"#f8fafc"'],
      ...EDGE,
      ["borderRadius", "12"],
      ["color", '"#0f172a"'],
      ["display", '"flex"'],
      ["flexDirection", '"column"'],
      ["gap", "16"],
      ["minHeight", "160"],
      // Empty, it has no width of its own to keep beside others in a row.
      ["minWidth", "120"],
      ["padding", "24"],
    ],
    tag: "div",
  },
  heading: {
    attributes: "",
    content: "Heading",
    style: [
      ["fontSize", "40"],
      ["fontWeight", "700"],
      ["letterSpacing", "-0.5"],
      ["lineHeight", "1.15"],
      ["margin", '"0 0 16px"'],
    ],
    tag: "h2",
  },
  line: {
    attributes: "",
    content: null,
    style: [
      ["backgroundColor", '"#cbd5e1"'],
      ["height", "2"],
      ["margin", '"16px 0"'],
      ["width", '"100%"'],
    ],
    tag: "div",
  },
  link: {
    attributes: ' href="#"',
    content: "Read more",
    style: [
      ["color", '"inherit"'],
      ["fontSize", "16"],
      ["fontWeight", "600"],
      ["textDecoration", '"underline"'],
    ],
    tag: "a",
  },
  row: {
    attributes: "",
    content: null,
    style: [
      ["backgroundColor", '"#f8fafc"'],
      ...EDGE,
      ["borderRadius", "12"],
      ["color", '"#0f172a"'],
      ["display", '"flex"'],
      ["flexDirection", '"row"'],
      ["gap", "16"],
      ["minHeight", "96"],
      // Empty, it has no width of its own to keep beside others in a row.
      ["minWidth", "120"],
      ["padding", "24"],
    ],
    tag: "div",
  },
  text: {
    attributes: "",
    content: "Write something here.",
    style: [
      ["fontSize", "18"],
      ["lineHeight", "1.6"],
      ["margin", '"0 0 16px"'],
    ],
    tag: "p",
  },
};

/** Elements whose content is not other elements. */
const CHILDLESS = new Set([
  "area",
  "base",
  "br",
  "circle",
  "col",
  "ellipse",
  "embed",
  "hr",
  "img",
  "input",
  "line",
  "link",
  "meta",
  "option",
  "path",
  "polygon",
  "polyline",
  "rect",
  "source",
  "svg",
  "textarea",
  "track",
  "wbr",
]);

const TEXT_ONLY = new Set(["h1", "h2", "h3", "h4", "h5", "h6", "p"]);

/** What may sit in a paragraph or heading without the browser closing it. */
const INLINE = new Set([
  "a",
  "b",
  "br",
  "button",
  "code",
  "em",
  "i",
  "img",
  "small",
  "span",
  "strong",
]);

/** Why `element` cannot hold a `childTag`, or undefined when it can. */
const cannotHold = (tree: Tree, element: JSXElement, childTag: string): string | undefined => {
  const tag = tagName(tree, element);

  if (isComponentTag(tag)) {
    const clip = importedNames(tree.source, tree.body, "areia").named.get(tag) === "Clip";

    // A component is only known to show children when it is given some.
    return clip || element.children.some((child) => isContent(tree, child))
      ? undefined
      : `${tag} does not show anything placed inside it. Place it before or after instead.`;
  }

  if (CHILDLESS.has(tag)) {
    return `A ${tag} element cannot hold other elements. Place it before or after instead.`;
  }

  return TEXT_ONLY.has(tag) && !INLINE.has(childTag)
    ? `A ${tag} element holds text only. Place it before or after instead.`
    : undefined;
};

const refuse = (reason: string | undefined): void => {
  if (reason !== undefined) {
    throw new AreiaError("EDIT_LOCKED", reason);
  }
};

/** Where new markup goes: beside `node`, or as its first or last child. */
export interface Slot {
  readonly mode: "after" | "before" | "first" | "last";
  readonly node: JSXElement;
}

export const destination = (
  tree: Tree,
  target: JSXElement,
  place: Place,
  childTag: string,
): Slot => {
  if (place === "inside") {
    refuse(cannotHold(tree, target, childTag));

    return { mode: "last", node: target };
  }

  const parent = tree.parents.get(target);

  if (parent?.type === "JSXElement") {
    refuse(cannotHold(tree, parent, childTag));

    return { mode: place, node: target };
  }

  if (parent?.type === "JSXFragment") {
    return { mode: place, node: target };
  }

  const lock = lockOf(tree, target);

  if (lock !== LOCKS.root) {
    refuse(lock);
  }

  // Nothing can sit beside the outermost element, so it goes inside.
  if (cannotHold(tree, target, childTag) !== undefined) {
    refuse("Nothing can go beside the outermost element, and it cannot hold anything.");
  }

  return { mode: place === "before" ? "first" : "last", node: target };
};

/**
 * The splices that put markup, rendered for its indentation, into a slot.
 * With `inPlace`, an element written on one line stays on it instead of
 * opening up, so nothing of it is touched but the place the markup goes.
 */
export const placement = (
  tree: Tree,
  { mode, node }: Slot,
  render: (indent: string) => string,
  inPlace = false,
): Splice[] => {
  const { source } = tree;
  const newline = newlineOf(source);
  const outer = indentOf(source, node.start);

  if (mode === "before" || mode === "after") {
    const at = mode === "before" ? node.start : node.end;
    const markup = render(outer);

    if (!startsLine(source, node.start) || !endsLine(source, node.end)) {
      return [{ end: at, mark: 0, start: at, text: markup }];
    }

    if (mode === "after") {
      return [
        { end: at, mark: newline.length + outer.length, start: at, text: newline + outer + markup },
      ];
    }

    const line = lineStartOf(source, node.start);

    return [{ end: line, mark: outer.length, start: line, text: outer + markup + newline }];
  }

  const { closingElement, openingElement } = node;

  const sibling = node.children.find(
    (child) => child.type === "JSXElement" && startsLine(source, child.start),
  );

  const indent = sibling ? indentOf(source, sibling.start) : outer + indentUnitOf(source);
  const markup = render(indent);
  const ownLine = newline + indent;

  if (closingElement === null) {
    // `<div />` opens up into a pair of tags.
    const slash = openingElement.end - 2;
    let from = slash;

    while (/\s/u.test(source.charAt(from - 1))) {
      from -= 1;
    }

    const open = source.slice(from, slash).includes("\n") ? `${newline}${outer}>` : ">";

    return [
      {
        end: openingElement.end,
        mark: open.length + ownLine.length,
        start: from,
        text: `${open}${ownLine}${markup}${newline}${outer}</${tagName(tree, node)}>`,
      },
    ];
  }

  const close = closingElement.start;
  const content = source.slice(openingElement.end, close);
  const filled = node.children.some((child) => isContent(tree, child));

  if (filled && mode === "first") {
    const at = openingElement.end;

    return /^\r?\n/u.test(content)
      ? [{ end: at, mark: ownLine.length, start: at, text: ownLine + markup }]
      : [{ end: at, mark: 0, start: at, text: markup }];
  }

  if (startsLine(source, close)) {
    const line = lineStartOf(source, close);

    return [{ end: line, mark: indent.length, start: line, text: indent + markup + newline }];
  }

  const closed = `${ownLine}${markup}${newline}${outer}`;

  if (!filled) {
    return [{ end: close, mark: ownLine.length, start: close, text: closed }];
  }

  // Content that would lose a space on its own lines stays where it is.
  if (inPlace || /^\s|\s$/u.test(content)) {
    return [{ end: close, mark: 0, start: close, text: markup }];
  }

  return [
    { end: openingElement.end, start: openingElement.end, text: ownLine },
    { end: close, mark: ownLine.length, start: close, text: closed },
  ];
};

const edited = (source: string, splices: readonly Splice[]): StructureEdit => {
  const spliced = splice(source, splices);

  return { edits: editsOf(source, splices), source: spliced.source, start: spliced.marked };
};

/** Add a new element of `kind`, styled with plain values the inspector edits. */
export const insertElement = (
  source: string,
  kind: ElementKind,
  target: number,
  place: Place,
  options?: EditOptions,
): StructureEdit => {
  const tree = readTree(source);
  const { attributes, content, style, tag } = KINDS[kind];
  const slot = destination(tree, elementAt(tree, target), place, tag);
  const declarations = new Declarations(tree, options?.tag);

  const reference = declarations.addStyle(kind, (indent) =>
    objectText(style, indent, indentUnitOf(source), newlineOf(source)),
  );

  const open = `<${tag} {...${declarations.callee("attrs")}(${reference})}${attributes}`;
  const markup = content === null ? `${open} />` : `${open}>${content}</${tag}>`;

  return edited(source, [...declarations.splices(), ...placement(tree, slot, () => markup)]);
};

/** Spans whose line breaks are part of a string. */
export const stringsIn = (source: string, element: JSXElement): Span[] => {
  const spans: Span[] = [];

  walk([element], (node) => {
    if (node.type === "TemplateLiteral" || isStringLiteral(source, node)) {
      spans.push(node);
    }
  });

  return spans;
};

export const moveElement = (
  source: string,
  start: number,
  target: number,
  place: Place,
): StructureEdit => {
  const tree = readTree(source);
  const element = elementAt(tree, start);
  const other = elementAt(tree, target);
  refuse(lockOf(tree, element));

  if (element === other && place !== "inside") {
    return { edits: [], source, start };
  }

  if (element.start <= other.start && other.end <= element.end) {
    refuse("An element cannot go inside itself.");
  }

  if (anchorOf(tree, element) !== anchorOf(tree, other)) {
    refuse("It can only move within the same component, list and condition.");
  }

  const slot = destination(tree, other, place, tagName(tree, element));

  if ((slot.mode === "first" || slot.mode === "last") && tree.parents.get(element) === slot.node) {
    const content = slot.node.children.filter((child) => isContent(tree, child));

    if (content.at(slot.mode === "first" ? 0 : -1) === element) {
      return { edits: [], source, start };
    }
  }

  const render = (indent: string): string => {
    const spliced = splice(source, reindent(source, element, indent, stringsIn(source, element)));

    return spliced.source.slice(element.start, spliced.at(element.end));
  };

  const moved = edited(source, [removal(source, element), ...placement(tree, slot, render, true)]);

  // Beside the neighbor it already stands by, it is cut and put back as it was.
  return moved.source === source ? { ...moved, edits: [] } : moved;
};

/** The copy's own `key`: a literal gets a suffix, a computed one is dropped. */
const keyEdit = (source: string, element: JSXElement): Splice[] =>
  element.openingElement.attributes.flatMap((attribute) => {
    if (attribute.type !== "JSXAttribute" || jsxName(attribute) !== "key") {
      return [];
    }

    const value =
      attribute.value?.type === "JSXExpressionContainer"
        ? attribute.value.expression
        : attribute.value;

    if (value && value.type !== "JSXEmptyExpression" && isStringLiteral(source, value)) {
      return [{ end: value.end - 1, start: value.end - 1, text: "-copy" }];
    }

    const space = /\s*$/u.exec(source.slice(0, attribute.start))?.[0].length ?? 0;

    return [{ end: attribute.end, start: attribute.start - space, text: "" }];
  });

/** A copy right after the element, with styles of its own. */
export const duplicateElement = (
  source: string,
  start: number,
  options?: EditOptions,
): StructureEdit => {
  const tree = readTree(source);
  const element = elementAt(tree, start);
  const parent = tree.parents.get(element);

  if (parent?.type !== "JSXElement" && parent?.type !== "JSXFragment") {
    refuse(lockOf(tree, element));
  }

  const declarations = new Declarations(tree, options?.tag);
  const copies = new Map<string, string>();
  const renames = keyEdit(source, element);
  const members: MemberExpression[] = [];

  walk([element], (node) => {
    if (node.type === "MemberExpression") {
      members.push(node);
    }
  });

  for (const member of members.toSorted((a, b) => a.start - b.start)) {
    if (
      member.computed ||
      member.object.type !== "Identifier" ||
      member.property.type !== "Identifier"
    ) {
      continue;
    }

    const { name } = member.object;
    const sheet = declarations.sheets.find((candidate) => candidate.name === name);
    const style = sheet && propertyOf(source, sheet.object, member.property.name);

    if (!sheet || !style || !declarations.isUsable(sheet)) {
      continue;
    }

    const reference = sliceOf(source, member);

    const copy =
      copies.get(reference) ??
      declarations.addStyle(member.property.name, () => sliceOf(source, style.value), sheet);

    copies.set(reference, copy);
    renames.push({ end: member.end, start: member.start, text: copy });
  }

  const renamed = splice(source, renames);
  const markup = renamed.source.slice(element.start, renamed.at(element.end));

  return edited(source, [
    ...declarations.splices(),
    ...placement(tree, { mode: "after", node: element }, () => markup),
  ]);
};

/** Remove an element and the styles, keyframes and imports only it used. */
export const removeElement = (source: string, start: number): StructureEdit => {
  const tree = readTree(source);
  const element = elementAt(tree, start);
  refuse(lockOf(tree, element));

  const swept = sweep(source, [removal(source, element)], usedBy(tree, element), 0);

  return { edits: swept.edits, source: swept.source, start: null };
};
