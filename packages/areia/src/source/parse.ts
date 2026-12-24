/**
 * One small parser shared by every source module: oxc parses `file.tsx` in
 * Node and in the browser, with ESTree output and UTF-16 offsets like `slice`.
 * A syntax error becomes a COMPILE_FAILED with no code frame.
 */
import { parseSync } from "oxc-parser";
import type {
  Expression,
  JSXAttribute,
  JSXOpeningElement,
  Node,
  ObjectExpression,
  Program,
  Span,
  StringLiteral,
  VariableDeclarator,
} from "oxc-parser";

import { AreiaError } from "../runtime/error.ts";

/** Any node: the walk visits everything, helpers narrow by `type`. */
export type AstNode = Node;

export type { Node } from "oxc-parser";

/** A literal's text, without the quotes it must be written back with. */
export interface Literal {
  readonly quote: string;
  readonly text: string;
}

/** A bare number, the only numeric form every literal position accepts. */
export const NUMBER = /^[+-]?(?:\d+\.?\d*|\.\d+)$/u;

const LOCK_REASONS = new Map([
  ["ArrayExpression", "lists several values"],
  ["Identifier", "is a variable"],
  ["ObjectExpression", "has conditional values"],
  ["TemplateLiteral", "is a computed template"],
]);

/** Parse a project file into its top-level statements. */
export const parseSource = (source: string): Program["body"] => {
  const { errors, program } = parseSync("file.tsx", source, {
    preserveParens: false,
  });

  const [first] = errors;

  if (first !== undefined) {
    const offset = first.labels[0]?.start ?? 0;
    const before = source.slice(0, offset);

    throw new AreiaError(
      "COMPILE_FAILED",
      `${before.split("\n").length}:${offset - before.lastIndexOf("\n")} ${first.message}`,
    );
  }

  return program.body;
};

export const sliceOf = (source: string, node: Span): string => source.slice(node.start, node.end);

/** Property names may be quoted: `"animationDelay": "1s"`. */
export const keyOf = (source: string, key: Span): string =>
  sliceOf(source, key).replaceAll(/["']/gu, "");

/** The module an import refers to, without its quotes. */
export const moduleOf = (source: string, node: Span): string =>
  sliceOf(source, node).replaceAll(/["']/gu, "");

/** Why a value cannot be edited, from its node type. */
export const lockReason = (type: string): string =>
  LOCK_REASONS.get(type) ?? "is not a single plain value";

/** A bare number or one clean quoted string; anything else is not editable. */
export const readLiteral = (source: string, node: Node): Literal | null => {
  const raw = sliceOf(source, node);

  if (NUMBER.test(raw)) {
    return { quote: "", text: raw };
  }

  const { quote, text } = STRING.exec(raw)?.groups ?? {};

  return quote === undefined || text === undefined ? null : { quote, text };
};

/** One quoted string or template without escapes, quotes or `${}` inside. */
const STRING = /^(?<quote>["'`])(?<text>[^"'`\\$]*)\k<quote>$/u;

/** A string literal: oxc calls every literal `Literal`, so quoted raw text
 *  is required as well. Narrows to the cooked `value`. */
export const isStringLiteral = (source: string, node: Node): node is StringLiteral => {
  if (node.type !== "Literal") {
    return false;
  }

  const raw = sliceOf(source, node);

  return raw.startsWith('"') || raw.startsWith("'");
};

const isNode = (value: unknown): value is Node =>
  value instanceof Object && "type" in value && "start" in value && "end" in value;

/** The nodes directly under `node`. */
export const childNodes = (node: Node): Node[] =>
  Object.values(node)
    .flatMap((value) => (Array.isArray(value) ? value : [value]))
    .filter((item) => isNode(item));

/** Every node under `roots`, parents before children. oxc's own `Visitor`
 *  is Node-only, so the walk stays: the browser entry does not export it. */
export const walk = (
  roots: readonly Node[],
  visit: (node: Node, parent: Node | undefined) => void,
): void => {
  const stack: [Node, Node | undefined][] = roots.map((root) => [root, undefined]);
  let next = stack.pop();

  while (next !== undefined) {
    const [node, parent] = next;
    visit(node, parent);

    for (const child of childNodes(node)) {
      stack.push([child, node]);
    }

    next = stack.pop();
  }
};

/** A JSX name as text; member tags have no single text. */
export const jsxName = (node: JSXAttribute | JSXOpeningElement): string | undefined => {
  const { name } = node;

  return name.type === "JSXIdentifier" ? name.name : undefined;
};

/** The name node of an element opener, for raw member tags like `<A.B>`. */
export const nameNode = (node: JSXOpeningElement): Span => node.name;

/** A JSX tag name, or null for member and namespaced tags. */
export const tagOf = (element: { openingElement: JSXOpeningElement }): string | null =>
  jsxName(element.openingElement) ?? null;

/** Local names a file imports from `module`: `import *` namespaces plus
 *  named imports as local to exported. */
export interface ImportedNames {
  readonly namespaces: readonly string[];
  readonly named: ReadonlyMap<string, string>;
}

export const importedNames = (
  source: string,
  body: readonly Node[],
  module: string,
): ImportedNames => {
  const namespaces: string[] = [];
  const named = new Map<string, string>();

  for (const statement of body) {
    if (statement.type !== "ImportDeclaration") {
      continue;
    }

    if (moduleOf(source, statement.source) !== module) {
      continue;
    }

    for (const specifier of statement.specifiers) {
      if (specifier.type === "ImportNamespaceSpecifier") {
        namespaces.push(specifier.local.name);
      } else if (specifier.type === "ImportSpecifier") {
        const { imported, local } = specifier;

        named.set(local.name, imported.type === "Identifier" ? imported.name : local.name);
      }
    }
  }

  return { named, namespaces };
};

/** Texts that call StyleX `create` in this module, e.g. `stylex.create`. */
export const createCallees = (source: string, body: readonly Node[]): Set<string> => {
  const { named, namespaces } = importedNames(source, body, "@stylexjs/stylex");
  const callees = new Set<string>();

  for (const namespace of namespaces) {
    callees.add(`${namespace}.create`);
  }

  for (const [local, exported] of named) {
    if (exported === "create") {
      callees.add(local);
    }
  }

  return callees;
};

/** A namespace passed to `stylex.create(...)`: `styles.headline`. */
export interface StyleNamespace {
  readonly id: string;
  readonly keyStart: number;
  /** The style object, or the one a dynamic style function returns. */
  readonly value: ObjectExpression | undefined;
  readonly dynamic: boolean;
  /** A sibling spread makes every value conditional. */
  readonly spread: boolean;
}

/** Declarations a top-level statement contributes: plain and exported. */
const declarationsOf = (statement: Node): readonly VariableDeclarator[] => {
  if (statement.type === "VariableDeclaration") {
    return statement.declarations;
  }

  if (
    statement.type === "ExportNamedDeclaration" &&
    statement.declaration !== null &&
    statement.declaration.type === "VariableDeclaration"
  ) {
    return statement.declaration.declarations;
  }

  return [];
};

/** The style object itself, or the one a dynamic style function returns. */
const styleObject = (value: Expression): ObjectExpression | undefined => {
  if (value.type === "ObjectExpression") {
    return value;
  }

  if (
    value.type === "ArrowFunctionExpression" &&
    value.expression === true &&
    value.body.type === "ObjectExpression"
  ) {
    return value.body;
  }

  return undefined;
};

/** Every namespace of every `stylex.create(...)` call, in source order. */
export const styleNamespaces = (source: string, body: readonly Node[]): StyleNamespace[] => {
  const callees = createCallees(source, body);
  const found: StyleNamespace[] = [];

  for (const statement of body) {
    for (const { id, init } of declarationsOf(statement)) {
      if (id.type !== "Identifier" || init === null || init.type !== "CallExpression") {
        continue;
      }

      if (!callees.has(sliceOf(source, init.callee))) {
        continue;
      }

      const [styles] = init.arguments;

      if (styles?.type !== "ObjectExpression") {
        continue;
      }

      for (const namespace of styles.properties) {
        if (
          namespace.type !== "Property" ||
          namespace.method !== false ||
          namespace.kind !== "init"
        ) {
          continue;
        }

        const { value } = namespace;
        const object = styleObject(value);

        found.push({
          dynamic: value.type === "ArrowFunctionExpression",
          id: `${id.name}.${keyOf(source, namespace.key)}`,
          keyStart: namespace.key.start,
          spread: (object?.properties ?? []).some((entry) => entry.type === "SpreadElement"),
          value: object,
        });
      }
    }
  }

  return found;
};
