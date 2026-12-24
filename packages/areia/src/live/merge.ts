/**
 * What merging two authors' edits needs to know about code: which spans are
 * single values, what a merge can spoil in a file, and what to cut when both
 * added the same thing. The live room runs this in a worker, so it parses
 * with Babel like the rest of the live code.
 */
import { packages } from "@babel/standalone";
import type { JSXOpeningElement, Node, ObjectExpression } from "@babel/types";

const isNode = (value: unknown): value is Node =>
  value instanceof Object && "type" in value && "start" in value;

/** The parsed program, or null when the text does not parse. */
export const parseCode = (text: string): Node | null => {
  try {
    return packages.parser.parse(text, {
      plugins: ["jsx", "typescript"],
      sourceType: "module",
    }).program;
  } catch {
    return null;
  }
};

/** Every node under `root`, each with the one holding it, in source order. */
export const walkCode = (root: Node, visit: (node: Node, parent: Node | null) => void): void => {
  const stack: (readonly [Node, Node | null])[] = [[root, null]];

  for (let next = stack.pop(); next !== undefined; next = stack.pop()) {
    const [node, parent] = next;
    visit(node, parent);

    const children = Object.values(node)
      .flatMap((value) => (Array.isArray(value) ? value : [value]))
      .filter((value) => isNode(value));

    for (const child of children.toReversed()) {
      stack.push([child, node]);
    }
  }
};

interface Span {
  readonly start: number;
  readonly end: number;
}

/** Babel gives every node it parses both offsets. */
const spanOf = ({ end, start }: Node): Span => ({
  end: end ?? 0,
  start: start ?? 0,
});

const sliceOf = (source: string, node: Node): string => {
  const { end, start } = spanOf(node);

  return source.slice(start, end);
};

/** A literal, attribute value or element text. */
export interface Value {
  readonly start: number;
  readonly end: number;
  readonly quoted: boolean;
  /** Text a person reads, where insertions merge. */
  readonly prose: boolean;
}

const FIXED = new Set(["BooleanLiteral", "NullLiteral", "NumericLiteral", "TemplateLiteral"]);

const isElement = (node: Node | null): boolean =>
  node?.type === "JSXElement" || node?.type === "JSXFragment";

/** Element text without the indentation around it, or null for blank lines. */
const textValue = (source: string, node: Node): Value | null => {
  const { end, start } = spanOf(node);
  const raw = source.slice(start, end);
  const lead = /^\s*\n\s*/u.exec(raw)?.[0].length ?? 0;
  const tail = /\s*\n\s*$/u.exec(raw.slice(lead))?.[0].length ?? 0;

  return lead === raw.length
    ? null
    : { end: end - tail, prose: true, quoted: false, start: start + lead };
};

const valueOf = (source: string, node: Node, parent: Node | null): Value | null => {
  const { end, start } = spanOf(node);

  if (node.type === "JSXText") {
    return textValue(source, node);
  }

  if (node.type === "StringLiteral") {
    const prose = parent?.type === "JSXAttribute" || parent?.type === "JSXExpressionContainer";

    return { end, prose, quoted: true, start };
  }

  // `{"two\nlines"}` is an element's text too: its braces come and go with it.
  if (node.type === "JSXExpressionContainer") {
    return isElement(parent) && node.expression.type === "StringLiteral"
      ? { end, prose: true, quoted: true, start }
      : null;
  }

  const fixed =
    FIXED.has(node.type) ||
    (node.type === "UnaryExpression" && node.operator === "-") ||
    (node.type === "Identifier" && parent?.type === "ObjectProperty" && parent.value === node);

  return fixed ? { end, prose: false, quoted: false, start } : null;
};

/** The values of a file, or null when it does not parse. */
export const valuesIn = (source: string): readonly Value[] | null => {
  const program = parseCode(source);

  if (program === null) {
    return null;
  }

  const values: Value[] = [];

  walkCode(program, (node, parent) => {
    const value = valueOf(source, node, parent);

    if (value) {
      values.push(value);
    }
  });

  return values;
};

const keyOf = (source: string, key: Node): string => sliceOf(source, key).replaceAll(/["']/gu, "");

interface Entry {
  readonly key: string;
  readonly property: Node;
  readonly value: Node;
}

const entriesOf = (source: string, object: ObjectExpression): Entry[] =>
  object.properties.flatMap((property) =>
    property.type === "ObjectProperty"
      ? [{ key: keyOf(source, property.key), property, value: property.value }]
      : [],
  );

interface Sheet {
  readonly name: string;
  readonly object: ObjectExpression;
}

interface Outline {
  readonly imports: Node[];
  readonly objects: ObjectExpression[];
  readonly openings: JSXOpeningElement[];
  /** `styles.title`, as read by name. */
  readonly members: Set<string>;
  readonly sheets: Sheet[];
  readonly texts: string[];
}

const outlineOf = (source: string, program: Node): Outline => {
  const outline: Outline = {
    imports: [],
    members: new Set(),
    objects: [],
    openings: [],
    sheets: [],
    texts: [],
  };

  walkCode(program, (node) => {
    if (node.type === "ImportDeclaration") {
      outline.imports.push(node);
    } else if (node.type === "ObjectExpression") {
      outline.objects.push(node);
    } else if (node.type === "JSXOpeningElement") {
      outline.openings.push(node);
    } else if (node.type === "JSXText") {
      outline.texts.push(sliceOf(source, node).trim());
    } else if (node.type === "MemberExpression" && !node.computed) {
      outline.members.add(sliceOf(source, node));
    } else if (node.type === "VariableDeclarator" && node.init?.type === "CallExpression") {
      const [object] = node.init.arguments;
      const create = sliceOf(source, node.init.callee) === "stylex.create";

      if (create && node.id.type === "Identifier" && object?.type === "ObjectExpression") {
        outline.sheets.push({ name: node.id.name, object });
      }
    }
  });

  return outline;
};

const CONDITION = /^(?:default$|[:@[])/u;

/** One entry that got another written into it. */
const nestedIn = (source: string, entry: ObjectExpression): string[] =>
  entriesOf(source, entry).flatMap(({ key, value }) => {
    if (value.type !== "ObjectExpression" || CONDITION.test(key)) {
      return [];
    }

    // An object under a style property holds only conditions.
    return entriesOf(source, value).every((inner) => CONDITION.test(inner.key))
      ? []
      : [`nested ${key}`];
  });

/** A value outside every style, or styles inside one another. */
const sheetFaults = (source: string, sheet: ObjectExpression): string[] =>
  entriesOf(source, sheet).flatMap(({ property, value }) => {
    if (value.type === "ArrowFunctionExpression") {
      return [];
    }

    return value.type === "ObjectExpression"
      ? nestedIn(source, value)
      : [`loose ${sliceOf(source, property)}`];
  });

/**
 * What a merge can spoil in a file: it does not parse, a style sheet holds a
 * value outside every style, an element names a style that is not there, or
 * a quoted text lost its braces and would show its quotes.
 */
export const faultsIn = (source: string): readonly string[] => {
  const program = parseCode(source);

  if (program === null) {
    return ["syntax"];
  }

  const { members, sheets, texts } = outlineOf(source, program);
  const found = texts.filter((text) => /^".*"$/u.test(text)).map((text) => `quoted ${text}`);

  for (const { name, object } of sheets) {
    const keys = new Set(entriesOf(source, object).map(({ key }) => key));
    found.push(...sheetFaults(source, object));

    for (const member of members) {
      if (member.startsWith(`${name}.`) && !keys.has(member.slice(name.length + 1))) {
        found.push(`missing ${member}`);
      }
    }
  }

  return found;
};

interface Cut {
  readonly start: number;
  readonly end: number;
  readonly insert: string;
}

/** How willingly a part of the file gives way; `fresh` text was just written. */
export interface Standing {
  readonly rank: (part: Span) => number;
  readonly fresh: (part: Span) => boolean;
}

/** A property or import with the comma and line it has to itself. */
const wholeLine = (source: string, node: Node): Cut => {
  const { end, start } = spanOf(node);
  const after = /^,?[ \t]*\r?\n?/u.exec(source.slice(end))?.[0].length ?? 0;
  const line = source.lastIndexOf("\n", start - 1) + 1;

  return source.slice(line, start).trim() === ""
    ? { end: end + after, insert: "", start: line }
    : { end: end + after, insert: "", start };
};

/** Cut the higher ranked of two nodes with the same key. */
const repeated = (
  source: string,
  nodes: readonly (readonly [string, Node])[],
  { rank }: Standing,
): Cut[] => {
  const seen = new Map<string, Node>();
  const cuts: Cut[] = [];

  for (const [key, node] of nodes) {
    const first = seen.get(key);

    if (!first) {
      seen.set(key, node);
      continue;
    }

    const other = rank(spanOf(node)) >= rank(spanOf(first)) ? node : first;

    if (rank(spanOf(other)) > 0) {
      cuts.push(wholeLine(source, other));
      seen.set(key, other === node ? first : node);
    }
  }

  return cuts;
};

/** Two `{...stylex.attrs()}` on one element, joined into the first. */
const joinedSpreads = (
  source: string,
  { attributes }: JSXOpeningElement,
  { rank }: Standing,
): Cut[] => {
  const spreads = attributes.flatMap((attribute) =>
    attribute.type === "JSXSpreadAttribute" && attribute.argument.type === "CallExpression"
      ? [{ attribute, call: attribute.argument }]
      : [],
  );

  const [first, ...rest] = spreads;

  if (!first || spreads.every(({ attribute }) => rank(spanOf(attribute)) === 0)) {
    return [];
  }

  const callee = sliceOf(source, first.call.callee);
  const same = rest.filter(({ call }) => sliceOf(source, call.callee) === callee);

  if (same.length === 0) {
    return [];
  }

  // Right before the closing parenthesis of the first call.
  const end = spanOf(first.call).end - 1;

  const added = same.flatMap(({ call }) =>
    call.arguments.map((argument) => `, ${sliceOf(source, argument)}`),
  );

  const removed = same.map(({ attribute }) => {
    const span = spanOf(attribute);

    return { end: span.end, insert: "", start: source.slice(0, span.start).trimEnd().length };
  });

  return [{ end, insert: added.join(""), start: end }, ...removed];
};

/**
 * Both authors added the same thing at once: a property, an import or a style
 * spread. Also a new property whose style the other removed meanwhile. The
 * cuts that put one file right, last first.
 */
export const leftoversIn = (source: string, standing: Standing): readonly Cut[] => {
  const program = parseCode(source);

  if (program === null) {
    return [];
  }

  const { imports, objects, openings, sheets } = outlineOf(source, program);
  const styles = new Set(sheets.map(({ object }) => object));

  const cuts = repeated(
    source,
    imports.map((node) => [sliceOf(source, node), node] as const),
    standing,
  );

  cuts.push(...openings.flatMap((opening) => joinedSpreads(source, opening, standing)));

  for (const object of objects) {
    const keyed: (readonly [string, Node])[] = [];

    for (const { key, property, value } of entriesOf(source, object)) {
      const style = value.type === "ObjectExpression" || value.type === "ArrowFunctionExpression";

      if (styles.has(object) && !style && standing.fresh(spanOf(property))) {
        cuts.push(wholeLine(source, property));
      } else {
        keyed.push([key, property]);
      }
    }

    cuts.push(...repeated(source, keyed, standing));
  }

  return cuts.toSorted((a, b) => b.start - a.start);
};
