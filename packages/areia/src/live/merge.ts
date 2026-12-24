/**
 * What two authors' edits of one file need to know about its code: which spans
 * are single values, and whether a file is sound. The live room runs this in a
 * worker, so it parses with Babel like the rest of the live code.
 */
import { packages } from "@babel/standalone";

/** Any node Babel parses. */
type Node = NonNullable<Parameters<typeof packages.types.cloneNode>[0]>;

type ObjectExpression = Extract<Node, { readonly type: "ObjectExpression" }>;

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

/** A pseudo-class, at-rule or `default`: what an object in a style is keyed by. */
const CONDITION = /^(?:default$|[:@[])/u;

const keysOf = (source: string, node: Node): string[] =>
  node.type === "ObjectExpression"
    ? node.properties.flatMap((property) =>
        property.type === "ObjectProperty" ? [keyOf(source, property.key)] : [],
      )
    : [];

/** What a file has twice where it may have it once: keys, imports, spreads. */
const repeatedIn = (source: string, node: Node): string[] => {
  let names: string[] = keysOf(source, node);

  if (node.type === "Program") {
    names = node.body.flatMap((statement) =>
      statement.type === "ImportDeclaration" ? [sliceOf(source, statement)] : [],
    );
  } else if (node.type === "JSXOpeningElement") {
    names = node.attributes.flatMap((attribute) =>
      attribute.type === "JSXSpreadAttribute" && attribute.argument.type === "CallExpression"
        ? [`{...${sliceOf(source, attribute.argument.callee)}()}`]
        : [],
    );
  }

  return names.filter((name, at) => names.indexOf(name) !== at).map((name) => `twice ${name}`);
};

/** Whether another style got written into this one. */
const nested = (source: string, style: Node): boolean =>
  style.type === "ObjectExpression" &&
  style.properties.some(
    (property) =>
      property.type === "ObjectProperty" &&
      !CONDITION.test(keyOf(source, property.key)) &&
      keysOf(source, property.value).some((key) => !CONDITION.test(key)),
  );

interface SheetReading {
  readonly styles: string[];
  readonly loose: string[];
}

/** The styles of a `stylex.create` sheet, and what is in the wrong place. */
const readSheet = (source: string, name: string, sheet: ObjectExpression): SheetReading => {
  const styles: string[] = [];
  const loose: string[] = [];

  for (const property of sheet.properties) {
    if (property.type !== "ObjectProperty") {
      continue;
    }

    styles.push(`${name}.${keyOf(source, property.key)}`);

    if (
      property.value.type !== "ObjectExpression" &&
      property.value.type !== "ArrowFunctionExpression"
    ) {
      loose.push(`loose ${sliceOf(source, property)}`);
    } else if (nested(source, property.value)) {
      loose.push(`nested ${sliceOf(source, property.key)}`);
    }
  }

  return { loose, styles };
};

/**
 * Why a file is unsound: it does not parse, repeats a key, import or spread,
 * holds a value outside every style or a style inside another, or names a style
 * that is not there.
 */
export const faultsIn = (source: string): readonly string[] => {
  const program = parseCode(source);

  if (program === null) {
    return ["syntax"];
  }

  const faults: string[] = [];
  const sheets = new Set<string>();
  const styles = new Set<string>();
  const named: string[] = [];

  walkCode(program, (node) => {
    faults.push(...repeatedIn(source, node));

    if (node.type === "MemberExpression" && !node.computed) {
      named.push(sliceOf(source, node));
    } else if (node.type === "VariableDeclarator" && node.init?.type === "CallExpression") {
      const [sheet] = node.init.arguments;
      const create = sliceOf(source, node.init.callee) === "stylex.create";

      if (create && node.id.type === "Identifier" && sheet?.type === "ObjectExpression") {
        const read = readSheet(source, node.id.name, sheet);
        sheets.add(node.id.name);
        faults.push(...read.loose);

        for (const style of read.styles) {
          styles.add(style);
        }
      }
    }
  });

  for (const member of named) {
    const [sheet = ""] = member.split(".");

    if (sheets.has(sheet) && !styles.has(member)) {
      faults.push(`missing ${member}`);
    }
  }

  return faults;
};
