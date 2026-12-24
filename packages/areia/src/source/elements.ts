import type { CallExpression, JSXElement, Node } from "oxc-parser";

/**
 * The stage marks a DOM node per host element as `file:start`, so the editor
 * needs the same address for every JSX host element: `readElements` lists each
 * lowercase tag with its `<` offset and the StyleX namespaces it spreads.
 */
import { importedNames, parseSource, sliceOf, tagOf, walk } from "./parse.ts";

export interface SourceElement {
  /** UTF-16 offset of the element's `<`, matching the compiler's mark. */
  readonly start: number;
  readonly tag: string;
  /** Namespace ids like `styles.headline` spread from StyleX attrs/props. */
  readonly styles: string[];
}

/** Bare `attrs`/`props` names imported from StyleX in this module. */
export const bareAttrs = (source: string, body: readonly Node[]): Set<string> => {
  const { named } = importedNames(source, body, "@stylexjs/stylex");
  const bare = new Set<string>();

  for (const [local, exported] of named) {
    if (exported === "attrs" || exported === "props") {
      bare.add(local);
    }
  }

  return bare;
};

/** The `{...stylex.attrs(...)}` calls spread onto an element, in order. */
export const styleCalls = (
  source: string,
  bare: ReadonlySet<string>,
  element: JSXElement,
): CallExpression[] =>
  element.openingElement.attributes.flatMap((attribute) => {
    if (attribute.type !== "JSXSpreadAttribute" || attribute.argument.type !== "CallExpression") {
      return [];
    }

    const { callee } = attribute.argument;
    const text = sliceOf(source, callee);

    const styled =
      text.endsWith(".attrs") ||
      text.endsWith(".props") ||
      (callee.type === "Identifier" && bare.has(callee.name));

    return styled ? [attribute.argument] : [];
  });

export const spreadStyles = (
  source: string,
  bare: ReadonlySet<string>,
  element: JSXElement,
): string[] =>
  styleCalls(source, bare, element).flatMap((call) =>
    call.arguments
      .filter((argument) => argument.type === "MemberExpression")
      .map((argument) => sliceOf(source, argument)),
  );

export const readElements = (source: string): SourceElement[] => {
  const body = parseSource(source);
  const bare = bareAttrs(source, body);
  const found: SourceElement[] = [];

  walk(body, (node) => {
    if (node.type !== "JSXElement") {
      return;
    }

    const tag = tagOf(node);

    if (tag === null || !/^[a-z]/u.test(tag)) {
      return;
    }

    found.push({
      start: node.start,
      styles: spreadStyles(source, bare, node),
      tag,
    });
  });

  return found.toSorted((a, b) => a.start - b.start);
};
