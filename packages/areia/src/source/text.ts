/**
 * Text on the canvas can live in the JSX itself, or in whichever file passes
 * it down as a prop. `findText` follows it to the one literal it comes from,
 * and locks it when there is no such single place.
 */
import type {
  Expression,
  JSXChild,
  JSXElement,
  Node,
  ParamPattern,
  Program,
  Span,
} from "oxc-parser";

import { resolveImport } from "../project.ts";
import type { ProjectFiles } from "../project.ts";
import { AreiaError } from "../runtime/error.ts";
import {
  importedNames,
  isStringLiteral,
  jsxName,
  parseSource,
  sliceOf,
  tagOf,
  walk,
} from "./parse.ts";

export interface TextSource {
  readonly file: string;
  /** The span `writeText` replaces. */
  readonly start: number;
  readonly end: number;
  /** Decides how the text is escaped. */
  readonly place: "attribute" | "code" | "jsx";
  readonly value: string;
  /** Why the text cannot be edited. Absent when it can. */
  readonly locked?: string;
}

/** A place in a project's syntax. */
interface Site {
  readonly body: Program["body"];
  readonly file: string;
  readonly source: string;
}

const ENTITIES = new Map([
  ["&amp;", "&"],
  ["&apos;", "'"],
  ["&gt;", ">"],
  ["&lt;", "<"],
  ["&nbsp;", "\u00A0"],
  ["&quot;", '"'],
]);

const ENTITY = /&(?:#(?<decimal>\d+)|#x(?<hex>[\da-f]+)|[a-z][\da-z]*);/giu;

/** Decoded text, or null when it has an entity we could not write back. */
export const decode = (raw: string): string | null => {
  let isKnown = true;

  const text = raw.replaceAll(ENTITY, (entity, decimal, hex) => {
    const code = decimal ? Number(decimal) : Number.parseInt(hex, 16);
    const known = ENTITIES.get(entity);
    isKnown &&= known !== undefined || !Number.isNaN(code);

    return known ?? (Number.isNaN(code) ? entity : String.fromCodePoint(code));
  });

  return isKnown ? text : null;
};

const encode = (text: string, characters: RegExp): string =>
  text.replaceAll(characters, (character) => `&#${character.codePointAt(0)};`);

const openSite = (files: ProjectFiles, file: string): Site => {
  const source = String(files.get(file));

  return { body: parseSource(source), file, source };
};

const lockedAt = (site: Site, node: Span, locked: string): TextSource => ({
  end: node.end,
  file: site.file,
  locked,
  place: "code",
  start: node.start,
  value: sliceOf(site.source, node),
});

const literalAt = (
  site: Site,
  { end, start }: Span,
  place: TextSource["place"],
  value: string | null,
): TextSource => ({
  end,
  file: site.file,
  locked: value === null ? "contains a special HTML entity" : undefined,
  place,
  start,
  value: value ?? site.source.slice(start, end),
});

/** JSX drops line breaks and the indentation around them. */
const readJsxText = (site: Site, node: Span): TextSource => {
  const raw = sliceOf(site.source, node);
  const before = /^\s*\n\s*/u.exec(raw)?.[0].length ?? 0;
  const after = /\s*\n\s*$/u.exec(raw.slice(before))?.[0].length ?? 0;
  const span = { end: node.end - after, start: node.start + before };

  const text = site.source.slice(span.start, span.end).replaceAll(/\s*\n\s*/gu, " ");

  return literalAt(site, span, "jsx", decode(text));
};

const isInside = (outer: Span, inner: Span): boolean =>
  outer.start <= inner.start && inner.end <= outer.end;

interface Component {
  readonly name: string;
  readonly props: ParamPattern | undefined;
}

/** The top-level component that `node` is written in. */
const componentAround = ({ body }: Site, node: Span): Component | null => {
  const statement = body.find((candidate) => isInside(candidate, node));

  const declaration =
    statement?.type === "ExportNamedDeclaration" ? statement.declaration : statement;

  if (declaration?.type === "FunctionDeclaration" && declaration.id) {
    return { name: declaration.id.name, props: declaration.params[0] };
  }

  if (declaration?.type === "VariableDeclaration") {
    for (const { id, init } of declaration.declarations) {
      if (
        id.type === "Identifier" &&
        init?.type === "ArrowFunctionExpression" &&
        isInside(init, node)
      ) {
        return { name: id.name, props: init.params[0] };
      }
    }
  }

  return null;
};

/** The prop an expression stands for: `{title}` or `{props.title}`. */
const propName = (
  { source }: Site,
  props: ParamPattern | undefined,
  expression: Expression,
): string | undefined => {
  if (props?.type === "Identifier") {
    const prefix = `${props.name}.`;
    const text = sliceOf(source, expression);

    return text.startsWith(prefix) ? text.slice(prefix.length) : undefined;
  }

  if (props?.type !== "ObjectPattern" || expression.type !== "Identifier") {
    return undefined;
  }

  for (const property of props.properties) {
    if (
      property.type === "Property" &&
      property.value.type === "Identifier" &&
      property.value.name === expression.name
    ) {
      return sliceOf(source, property.key);
    }
  }

  return undefined;
};

/** What `component`, exported by `from`, is called in this file. */
const localName = (
  files: ProjectFiles,
  { body, file, source }: Site,
  from: string,
  component: string,
): string | undefined => {
  if (file === from) {
    return component;
  }

  for (const statement of body) {
    const specifier = statement.type === "ImportDeclaration" ? statement.source.value : "";

    if (specifier.startsWith(".") && resolveImport(files, file, specifier) === from) {
      const { named } = importedNames(source, body, specifier);

      for (const [local, exported] of named) {
        if (exported === component) {
          return local;
        }
      }
    }
  }

  return undefined;
};

interface Passed {
  readonly site: Site;
  /** The attribute's value, or null where it is missing. */
  readonly value: Node | null;
}

/** What every use of `component` in the project passes as `prop`. */
const passedValues = (
  files: ProjectFiles,
  from: string,
  component: string,
  prop: string,
): Passed[] =>
  [...files.keys()]
    .filter((file) => file.endsWith(".tsx"))
    .flatMap((file) => {
      const site = openSite(files, file);
      const name = localName(files, site, from, component);
      const values: Passed[] = [];

      walk(site.body, (node) => {
        if (node.type !== "JSXElement" || !name || tagOf(node) !== name) {
          return;
        }

        const attribute = node.openingElement.attributes
          .filter((candidate) => candidate.type === "JSXAttribute")
          .find((candidate) => jsxName(candidate) === prop);

        values.push({ site, value: attribute?.value ?? null });
      });

      return values;
    });

const readExpression = (files: ProjectFiles, site: Site, expression: Expression): TextSource => {
  if (isStringLiteral(site.source, expression)) {
    return literalAt(site, expression, "code", expression.value);
  }

  const component = componentAround(site, expression);
  const prop = component && propName(site, component.props, expression);

  if (!component || !prop) {
    return lockedAt(site, expression, "is computed in code");
  }

  const [passed, ...others] = passedValues(files, site.file, component.name, prop);

  if (!passed?.value || others.length > 0) {
    return lockedAt(
      site,
      expression,
      others.length > 0
        ? `is the "${prop}" prop, set in ${others.length + 1} places`
        : `is the "${prop}" prop, which nothing sets`,
    );
  }

  const { value } = passed;

  return value.type === "JSXExpressionContainer" && value.expression.type !== "JSXEmptyExpression"
    ? readExpression(files, passed.site, value.expression)
    : literalAt(
        passed.site,
        value,
        "attribute",
        decode(sliceOf(passed.site.source, value).slice(1, -1)),
      );
};

const isContent = (site: Site, child: JSXChild): boolean =>
  !(child.type === "JSXExpressionContainer" && child.expression.type === "JSXEmptyExpression") &&
  !/^\s*\n\s*$/u.test(sliceOf(site.source, child));

/** The text of the JSX element that starts at `start`, or null without any. */
export const findText = (files: ProjectFiles, file: string, start: number): TextSource | null => {
  const site = openSite(files, file);
  const elements: JSXElement[] = [];

  walk(site.body, (node) => {
    if (node.type === "JSXElement" && node.start === start) {
      elements.push(node);
    }
  });

  const children = (elements[0]?.children ?? []).filter((child) => isContent(site, child));

  const [child] = children;

  if (!child || children.every(({ type }) => type === "JSXElement")) {
    return null;
  }

  if (children.length > 1) {
    return lockedAt(site, child, "is mixed with other content");
  }

  if (child.type === "JSXText") {
    return readJsxText(site, child);
  }

  return child.type === "JSXExpressionContainer" && child.expression.type !== "JSXEmptyExpression"
    ? readExpression(files, site, child.expression)
    : null;
};

/** A file's new source after an edit. */
export interface EditedFile {
  readonly file: string;
  readonly source: string;
}

const WRITERS = {
  attribute: (value) => `"${encode(value, /["&\n\r]/gu)}"`,
  code: (value) => JSON.stringify(value),
  // JSX would fold line breaks into spaces anyway.
  jsx: (value) => encode(value.replaceAll(/\s*\n\s*/gu, " "), /[&<>{}]/gu),
} satisfies Record<TextSource["place"], (value: string) => string>;

export const writeText = (
  files: ProjectFiles,
  { end, file, locked, place, start }: TextSource,
  value: string,
): EditedFile => {
  if (locked !== undefined) {
    throw new AreiaError("EDIT_LOCKED", `the text ${locked}`);
  }

  const source = String(files.get(file));

  return {
    file,
    source: source.slice(0, start) + WRITERS[place](value) + source.slice(end),
  };
};
