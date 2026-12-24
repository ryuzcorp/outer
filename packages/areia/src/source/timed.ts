/**
 * What a timeline needs beside `readTracks`: which element uses which
 * animation style, which clips surround it, and which other files its
 * components come from. `readTracks` lists one file's timings; an element's
 * place on the composition's clock depends on all of this.
 */
import type { JSXElement, Node } from "oxc-parser";

import {
  importedNames,
  isStringLiteral,
  keyOf,
  moduleOf,
  parseSource,
  readLiteral,
  sliceOf,
  styleNamespaces,
  tagOf,
  walk,
} from "./parse.ts";
import { decode } from "./text.ts";

export interface TimedElement {
  /** UTF-16 offset of the element's `<`, matching the compiler's mark. */
  readonly start: number;
  readonly tag: string;
  /** Its own short text; a clip borrows its first child's. */
  readonly text: string;
  /** Style expressions spread onto it: `styles.title`, `h1`. */
  readonly styles: readonly string[];
  /** Animation properties its inline `style` sets over its styles. */
  readonly overrides: readonly string[];
  /** The top-level declaration it is written in. */
  readonly owner: string;
  /** Sum of the `start`s of the clips around it, inside that declaration. */
  readonly clipStart: number;
}

export interface TimedImport {
  readonly specifier: string;
  /** The exported name, or `default`. */
  readonly name: string;
}

export interface TimedSource {
  /** Every JSX element, in source order. */
  readonly elements: readonly TimedElement[];
  /** Relative imports by local name. */
  readonly imports: ReadonlyMap<string, TimedImport>;
  /** Names that stand for one style: `const { h1 } = styles`. */
  readonly aliases: ReadonlyMap<string, string>;
  /** `animationIterationCount` by style id; infinite is `Infinity`. */
  readonly iterations: ReadonlyMap<string, number>;
  /** The declaration the file default-exports. */
  readonly defaultName: string | null;
}

const TEXT_LIMIT = 40;

const isNode = (value: unknown): value is Node =>
  value instanceof Object && "type" in value && "start" in value && "end" in value;

/** A node's direct children, in source order. */
const childrenOf = (node: Node): Node[] =>
  Object.values(node)
    .flatMap((value) => (Array.isArray(value) ? value : [value]))
    .filter(isNode)
    .toSorted((a, b) => a.start - b.start);

const ownText = (source: string, element: JSXElement): string => {
  const parts: string[] = [];

  for (const child of element.children) {
    if (child.type === "JSXText") {
      const raw = sliceOf(source, child);
      parts.push(decode(raw) ?? raw);
    } else if (child.type === "JSXExpressionContainer") {
      if (
        child.expression.type !== "JSXEmptyExpression" &&
        isStringLiteral(source, child.expression)
      ) {
        parts.push(child.expression.value);
      } else {
        const literal = readLiteral(source, child.expression);

        if (literal && literal.quote !== "") {
          parts.push(literal.text);
        }
      }
    }
  }

  const text = parts.join(" ").replaceAll(/\s+/gu, " ").trim();

  return text.length > TEXT_LIMIT ? `${text.slice(0, TEXT_LIMIT - 1)}…` : text;
};

/** Every `a.b` and bare name among the arguments of a StyleX spread. */
const styleRefs = (source: string, bare: ReadonlySet<string>, element: JSXElement): string[] => {
  const refs: string[] = [];

  const collect = (node: Node): void => {
    if (node.type === "MemberExpression" || node.type === "Identifier") {
      refs.push(sliceOf(source, node));
    } else {
      for (const child of childrenOf(node)) {
        collect(child);
      }
    }
  };

  for (const attribute of element.openingElement.attributes) {
    if (attribute.type !== "JSXSpreadAttribute" || attribute.argument.type !== "CallExpression") {
      continue;
    }

    const { callee } = attribute.argument;
    const name = sliceOf(source, callee);

    if (name.endsWith(".attrs") || name.endsWith(".props") || bare.has(name)) {
      for (const argument of attribute.argument.arguments) {
        collect(argument);
      }
    }
  }

  return refs;
};

const inlineOverrides = (source: string, element: JSXElement): string[] => {
  const names: string[] = [];

  for (const attribute of element.openingElement.attributes) {
    if (
      attribute.type !== "JSXAttribute" ||
      attribute.name.type !== "JSXIdentifier" ||
      attribute.name.name !== "style" ||
      attribute.value?.type !== "JSXExpressionContainer" ||
      attribute.value.expression.type !== "ObjectExpression"
    ) {
      continue;
    }

    for (const property of attribute.value.expression.properties) {
      if (property.type === "Property") {
        const key = keyOf(source, property.key);

        if (key.startsWith("animation")) {
          names.push(key);
        }
      }
    }
  }

  return names;
};

/** A clip's literal `start`; anything computed counts as 0. */
const startOf = (source: string, element: JSXElement): number => {
  for (const attribute of element.openingElement.attributes) {
    if (
      attribute.type === "JSXAttribute" &&
      attribute.name.type === "JSXIdentifier" &&
      attribute.name.name === "start" &&
      attribute.value?.type === "JSXExpressionContainer"
    ) {
      const literal = readLiteral(source, attribute.value.expression);

      return literal?.quote === "" ? Number(literal.text) : 0;
    }
  }

  return 0;
};

/** The name a top-level statement declares, and whether it is the default. */
const declared = (statement: Node): { name: string; isDefault: boolean }[] => {
  if (statement.type === "ExportDefaultDeclaration") {
    const { declaration } = statement;

    if (declaration.type === "Identifier") {
      return [{ isDefault: true, name: declaration.name }];
    }

    const id = "id" in declaration ? declaration.id : null;

    return [{ isDefault: true, name: id?.type === "Identifier" ? id.name : "default" }];
  }

  const inner =
    statement.type === "ExportNamedDeclaration" ? (statement.declaration ?? statement) : statement;

  if (inner.type === "FunctionDeclaration") {
    return inner.id ? [{ isDefault: false, name: inner.id.name }] : [];
  }

  if (inner.type !== "VariableDeclaration") {
    return [];
  }

  return inner.declarations.flatMap(({ id }) =>
    id.type === "Identifier" ? [{ isDefault: false, name: id.name }] : [],
  );
};

const readImports = (source: string, body: readonly Node[]): Map<string, TimedImport> => {
  const imports = new Map<string, TimedImport>();

  for (const statement of body) {
    if (statement.type !== "ImportDeclaration") {
      continue;
    }

    const specifier = moduleOf(source, statement.source);

    if (!specifier.startsWith(".")) {
      continue;
    }

    for (const entry of statement.specifiers) {
      if (entry.type === "ImportSpecifier") {
        const { imported, local } = entry;

        imports.set(local.name, {
          name: imported.type === "Identifier" ? imported.name : local.name,
          specifier,
        });
      } else if (entry.type === "ImportDefaultSpecifier") {
        imports.set(entry.local.name, { name: "default", specifier });
      }
    }
  }

  return imports;
};

/** `const { h1 } = styles` and `const h1 = styles.h1`, exported or not. */
const readAliases = (
  source: string,
  body: readonly Node[],
  styles: ReadonlySet<string>,
): Map<string, string> => {
  const aliases = new Map<string, string>();

  walk(body, (node) => {
    if (node.type !== "VariableDeclarator" || node.init === null) {
      return;
    }

    const { id, init } = node;

    if (id.type === "Identifier" && init.type === "MemberExpression") {
      const target = sliceOf(source, init);

      if (styles.has(target)) {
        aliases.set(id.name, target);
      }
    } else if (id.type === "ObjectPattern" && init.type === "Identifier") {
      for (const property of id.properties) {
        if (property.type !== "Property" || property.value.type !== "Identifier") {
          continue;
        }

        const target = `${init.name}.${keyOf(source, property.key)}`;

        if (styles.has(target)) {
          aliases.set(property.value.name, target);
        }
      }
    }
  });

  return aliases;
};

export const readTimed = (source: string): TimedSource => {
  const body = parseSource(source);
  const { named } = importedNames(source, body, "areia");
  const stylex = importedNames(source, body, "@stylexjs/stylex").named;

  const bare = new Set(
    [...stylex].flatMap(([local, exported]) =>
      exported === "attrs" || exported === "props" ? [local] : [],
    ),
  );

  const elements: TimedElement[] = [];
  let defaultName: string | null = null;

  const visit = (node: Node, owner: string, clipStart: number): void => {
    let inside = clipStart;

    if (node.type === "JSXElement") {
      const tag = tagOf(node);

      if (tag !== null) {
        const clip = named.get(tag) === "Clip";
        const child = node.children.find(({ type }) => type === "JSXElement");

        const childText =
          clip && child?.type === "JSXElement" ? ownText(source, child) || tagOf(child) : null;

        elements.push({
          clipStart,
          overrides: inlineOverrides(source, node),
          owner,
          start: node.start,
          styles: styleRefs(source, bare, node),
          tag: clip ? "Clip" : tag,
          text: ownText(source, node) || (childText ?? ""),
        });

        if (clip) {
          inside += startOf(source, node);
        }
      }
    }

    for (const childNode of childrenOf(node)) {
      visit(childNode, owner, inside);
    }
  };

  for (const statement of body) {
    const names = declared(statement);
    const main = names.find(({ isDefault }) => isDefault);

    if (main) {
      defaultName = main.name;
    }

    visit(statement, names[0]?.name ?? "", 0);
  }

  const iterations = new Map<string, number>();
  const ids = new Set<string>();

  for (const { id, value } of styleNamespaces(source, body)) {
    ids.add(id);

    for (const property of value?.properties ?? []) {
      if (
        property.type !== "Property" ||
        keyOf(source, property.key) !== "animationIterationCount"
      ) {
        continue;
      }

      const literal = readLiteral(source, property.value);
      const count = literal?.text === "infinite" ? Number.POSITIVE_INFINITY : Number(literal?.text);

      if (count >= 0) {
        iterations.set(id, count);
      }
    }
  }

  return {
    aliases: readAliases(source, body, ids),
    defaultName,
    elements: elements.toSorted((a, b) => a.start - b.start),
    imports: readImports(source, body),
    iterations,
  };
};
