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
import { bareAttrs, styleCalls } from "./elements.ts";
import {
  importedNames,
  isStringLiteral,
  jsxName,
  keyOf,
  parseSource,
  readLiteral,
  sliceOf,
  styleNamespaces,
  tagOf,
  walk,
} from "./parse.ts";
import { propertyOf } from "./sheet.ts";
import type { EditOptions } from "./sheet.ts";
import { splice } from "./splice.ts";
import { setStyles } from "./styling.ts";
import { readTree } from "./tree.ts";

export interface TextSource {
  readonly file: string;
  /** The span `writeText` replaces. */
  readonly start: number;
  readonly end: number;
  /** Decides how the text is escaped. */
  readonly place: "attribute" | "code" | "jsx";
  readonly value: string;
  /** The element whose rendered text this edits, when known. */
  readonly host?: {
    readonly file: string;
    readonly start: number;
  };
  /** Why the text cannot be edited. Absent when it can. */
  readonly locked?: string;
}

/** Host elements whose empty body still holds editable text. */
const TEXT_TAGS = new Set([
  "a",
  "blockquote",
  "button",
  "caption",
  "cite",
  "code",
  "dd",
  "dt",
  "em",
  "figcaption",
  "h1",
  "h2",
  "h3",
  "h4",
  "h5",
  "h6",
  "label",
  "legend",
  "li",
  "mark",
  "p",
  "pre",
  "q",
  "small",
  "span",
  "strong",
  "sub",
  "summary",
  "sup",
  "td",
  "th",
  "time",
]);

/** `whiteSpace` values that render literal `\n` characters as line breaks. */
const PRESERVES_BREAKS = new Set(["break-spaces", "pre", "pre-line", "pre-wrap"]);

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

  const [element] = elements;

  if (!element) {
    return null;
  }

  const host = { file, start };
  const children = element.children.filter((child) => isContent(site, child));
  const [child] = children;

  if (!child) {
    const tag = tagOf(element);

    if (
      tag !== null &&
      TEXT_TAGS.has(tag) &&
      element.closingElement !== null &&
      element.children.every(({ type }) => type === "JSXText")
    ) {
      return {
        end: element.closingElement.start,
        file,
        host,
        place: "jsx",
        start: element.openingElement.end,
        value: "",
      };
    }

    return null;
  }

  if (children.every(({ type }) => type === "JSXElement")) {
    return null;
  }

  if (children.length > 1) {
    return { ...lockedAt(site, child, "is mixed with other content"), host };
  }

  if (child.type === "JSXText") {
    return { ...readJsxText(site, child), host };
  }

  return child.type === "JSXExpressionContainer" && child.expression.type !== "JSXEmptyExpression"
    ? { ...readExpression(files, site, child.expression), host }
    : null;
};

/** A file's new source after an edit. */
export interface EditedFile {
  readonly file: string;
  readonly source: string;
}

/** Inline `whiteSpace` value on `element`: `undefined` when absent, `null` when computed. */
const inlineWhiteSpace = (source: string, element: JSXElement): string | null | undefined => {
  const inline = element.openingElement.attributes
    .filter((attribute) => attribute.type === "JSXAttribute")
    .find((attribute) => jsxName(attribute) === "style");

  if (!inline) {
    return undefined;
  }

  const expression =
    inline.value?.type === "JSXExpressionContainer" ? inline.value.expression : null;

  if (expression?.type !== "ObjectExpression") {
    return null;
  }

  const prop = propertyOf(source, expression, "whiteSpace");

  if (!prop) {
    return undefined;
  }

  return readLiteral(source, prop.value)?.text ?? null;
};

/** Local names aliased to one namespace of `styles`: `const { h1 } = styles`. */
const styleAliases = (
  source: string,
  body: Program["body"],
  namespaces: ReadonlySet<string>,
): Map<string, string> => {
  const aliases = new Map<string, string>();

  walk(body, (node) => {
    if (node.type !== "VariableDeclarator" || node.init === null) {
      return;
    }

    const { id, init } = node;

    if (id.type === "Identifier" && init.type === "MemberExpression") {
      const target = sliceOf(source, init);

      if (namespaces.has(target)) {
        aliases.set(id.name, target);
      }
    } else if (id.type === "ObjectPattern" && init.type === "Identifier") {
      for (const property of id.properties) {
        if (property.type === "Property" && property.value.type === "Identifier") {
          const target = `${init.name}.${keyOf(source, property.key)}`;

          if (namespaces.has(target)) {
            aliases.set(property.value.name, target);
          }
        }
      }
    }
  });

  return aliases;
};

const styleArgId = (
  source: string,
  argument: Node,
  aliases: ReadonlyMap<string, string>,
): string | undefined => {
  if (argument.type === "MemberExpression") {
    return sliceOf(source, argument);
  }

  return argument.type === "Identifier" ? aliases.get(argument.name) : undefined;
};

/** Whether the element at `start` already renders literal `\n` as line breaks. */
const preservesBreaks = (source: string, start: number): boolean => {
  const tree = readTree(source);
  const element = tree.elements.get(start);

  if (!element) {
    return false;
  }

  const inline = inlineWhiteSpace(source, element);

  if (inline !== undefined) {
    return inline !== null && PRESERVES_BREAKS.has(inline);
  }

  const namespaces = new Map(
    styleNamespaces(source, tree.body).map((entry) => [entry.id, entry] as const),
  );

  const aliases = styleAliases(source, tree.body, new Set(namespaces.keys()));
  let whiteSpace: string | null = null;

  for (const call of styleCalls(source, bareAttrs(source, tree.body), element)) {
    for (const argument of call.arguments) {
      const raw = styleArgId(source, argument, aliases);
      const entry = raw === undefined ? undefined : namespaces.get(raw);

      const prop =
        entry?.value && !entry.dynamic && !entry.spread
          ? propertyOf(source, entry.value, "whiteSpace")
          : undefined;

      if (!prop) {
        continue;
      }

      const target =
        prop.value.type === "ObjectExpression"
          ? propertyOf(source, prop.value, "default")?.value
          : prop.value;

      whiteSpace = target ? (readLiteral(source, target)?.text ?? null) : null;
    }
  }

  return whiteSpace !== null && PRESERVES_BREAKS.has(whiteSpace);
};

const isTextTagAt = (source: string, start: number): boolean => {
  const element = readTree(source).elements.get(start);
  const tag = element ? tagOf(element) : null;

  return tag !== null && TEXT_TAGS.has(tag);
};

export const writeText = (
  files: ProjectFiles,
  { end, file, host, locked, place, start }: TextSource,
  value: string,
  options?: EditOptions,
): EditedFile => {
  if (locked !== undefined) {
    throw new AreiaError("EDIT_LOCKED", `the text ${locked}`);
  }

  const source = String(files.get(file));
  const hasBreak = /[\r\n]/u.test(value);

  let written: string;

  if (place === "attribute") {
    written = `"${encode(value, /["&\n\r]/gu)}"`;
  } else if (place === "code") {
    written = JSON.stringify(value);
  } else if (hasBreak) {
    written = `{${JSON.stringify(value)}}`;
  } else if (value === "" && host && host.file === file && !isTextTagAt(source, host.start)) {
    // Non-text containers keep an explicit empty string so they stay editable.
    written = '{""}';
  } else {
    written = encode(value, /[&<>{}]/gu);
  }

  const spliced = splice(source, [{ end, start, text: written }]);

  if (hasBreak && host !== undefined) {
    const hostSource = host.file === file ? spliced.source : String(files.get(host.file) ?? "");
    const hostStart = host.file === file ? spliced.at(host.start) : host.start;

    if (!preservesBreaks(hostSource, hostStart)) {
      if (host.file !== file) {
        throw new AreiaError(
          "EDIT_LOCKED",
          `Line breaks need whiteSpace set on the element in ${host.file} first.`,
        );
      }

      return {
        file,
        source: setStyles(spliced.source, hostStart, { whiteSpace: "pre-line" }, options).source,
      };
    }
  }

  return { file, source: spliced.source };
};
