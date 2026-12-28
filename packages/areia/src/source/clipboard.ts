/**
 * Copy an element and paste it anywhere in the project: its markup travels
 * with the StyleX entries, keyframes and imports it names. Markup that reads
 * its component's own values cannot leave that component.
 */
import type { Node, Span } from "oxc-parser";

import { AreiaError } from "../runtime/error.ts";
import { importedNames, keyOf, sliceOf, walk } from "./parse.ts";
import {
  Declarations,
  isReference,
  propertyOf,
  referencesIn,
  sheetsOf,
  taggedKey,
} from "./sheet.ts";
import type { EditOptions, Sheet } from "./sheet.ts";
import { editsOf, newlineOf, reindent, splice } from "./splice.ts";
import type { Splice } from "./splice.ts";
import { destination, placement, stringsIn } from "./structure.ts";
import type { Place, StructureEdit } from "./structure.ts";
import { elementAt, isFunction, readTree, tagName } from "./tree.ts";
import type { Tree } from "./tree.ts";

const STYLEX = "@stylexjs/stylex";

/** An import the copy needs: where from, and under which exported name. */
interface Needed {
  /** A package name, or a project path without a leading slash. */
  readonly from: string;
  readonly project: boolean;
  /** Null for the default export, `*` for the whole module. */
  readonly imported: string | null;
}

/** A name in copied code to rewrite: an import, keyframes, a style or `stylex.attrs`. */
interface Reference extends Span {
  readonly name: string;
  /** `{ name }` in an object, so the key stays when the name changes. */
  readonly shorthand: boolean;
}

/** A piece of copied code, its own indentation taken off every line. */
interface Snippet {
  readonly text: string;
  readonly references: readonly Reference[];
  /** Where its strings are: their lines are content, not layout. */
  readonly strings: readonly Span[];
}

export interface Clipping {
  /** The element. */
  readonly markup: Snippet;
  readonly tag: string;
  readonly imports: ReadonlyMap<string, Needed>;
  /** `styles.title` to its key and object. */
  readonly styles: ReadonlyMap<string, Snippet & { readonly key: string }>;
  readonly keyframes: ReadonlyMap<string, string>;
}

const BOUND = "This uses values from its component, so it cannot be copied. Duplicate it instead.";

/**
 * A module specifier's place in the project, or the package itself. A path is
 * taken as written, the way the website's build reads it: nothing in it is
 * decoded, so it lands in another file as the same text.
 */
const resolved = (file: string, specifier: string) => {
  const project = specifier.startsWith(".");

  if (!project) {
    return { from: specifier, project };
  }

  const path = file.split("/").slice(0, -1);

  for (const segment of specifier.split("/")) {
    if (segment === "..") {
      path.pop();
    } else if (segment !== "." && segment !== "") {
      path.push(segment);
    }
  }

  return { from: path.join("/"), project } satisfies Pick<Needed, "from" | "project">;
};

/** `from` (a project path) as `file` imports it. */
const relative = (file: string, from: string): string => {
  const at = file.split("/").slice(0, -1);
  const to = from.split("/");
  let shared = 0;

  while (shared < at.length && shared < to.length - 1 && at[shared] === to[shared]) {
    shared += 1;
  }

  const up = "../".repeat(at.length - shared);

  return `${up === "" ? "./" : up}${to.slice(shared).join("/")}`;
};

const importsOf = (tree: Tree, file: string): Map<string, Needed> => {
  const found = new Map<string, Needed>();

  for (const statement of tree.body) {
    if (statement.type !== "ImportDeclaration") {
      continue;
    }

    const where = resolved(file, statement.source.value);

    for (const specifier of statement.specifiers) {
      let imported: string | null = null;

      if (specifier.type === "ImportNamespaceSpecifier") {
        imported = "*";
      } else if (specifier.type === "ImportSpecifier") {
        imported =
          specifier.imported.type === "Identifier" ? specifier.imported.name : specifier.local.name;
      }

      found.set(specifier.local.name, { ...where, imported });
    }
  }

  return found;
};

/** Names bound by functions and declarations anywhere in the file. */
const boundNames = (tree: Tree, inside: Span | null): Set<string> => {
  const names = new Set<string>();

  const bind = (pattern: Node): void => {
    walk([pattern], (node) => {
      if (node.type === "Identifier") {
        names.add(node.name);
      }
    });
  };

  for (const node of tree.nodes) {
    if (inside && (node.start < inside.start || node.end > inside.end)) {
      continue;
    }

    if (node.type === "VariableDeclarator") {
      bind(node.id);
    } else if (isFunction(node)) {
      for (const param of node.params) {
        bind(param);
      }

      if (node.type === "FunctionDeclaration" && node.id) {
        names.add(node.id.name);
      }
    }
  }

  return names;
};

/** A top-level `const name = stylex.keyframes(body)`. */
const keyframesBody = (tree: Tree, name: string): string | null => {
  const { named, namespaces } = importedNames(tree.body, STYLEX);

  const callees = new Set([
    ...namespaces.map((local) => `${local}.keyframes`),
    ...[...named].flatMap(([local, imported]) => (imported === "keyframes" ? [local] : [])),
  ]);

  for (const statement of tree.body) {
    if (statement.type !== "VariableDeclaration") {
      continue;
    }

    for (const { id, init } of statement.declarations) {
      const [body] = init?.type === "CallExpression" ? init.arguments : [];

      if (
        id.type === "Identifier" &&
        id.name === name &&
        init?.type === "CallExpression" &&
        callees.has(sliceOf(tree.source, init.callee)) &&
        body !== undefined
      ) {
        return sliceOf(tree.source, body);
      }
    }
  }

  return null;
};

/** The reference an identifier makes, as `name` is known where it was copied. */
const referenceAt = (tree: Tree, node: Node, name: string): Reference => {
  const parent = tree.parents.get(node);

  return {
    end: node.end,
    name,
    shorthand: parent?.type === "Property" && parent.shorthand,
    start: node.start,
  };
};

/** `node`'s text, its later lines moved back to no indentation. */
const snippetOf = (source: string, node: Node, references: readonly Reference[]): Snippet => {
  const strings = stringsIn(source, node);
  const moved = splice(source, reindent(source, node, "", strings));
  const from = node.start;

  const shifted = <Spanned extends Span>(span: Spanned): Spanned => ({
    ...span,
    end: moved.at(span.end) - from,
    start: moved.at(span.start) - from,
  });

  return {
    references: references.toSorted((a, b) => a.start - b.start).map(shifted),
    strings: strings.map(({ end, start }) => shifted({ end, start })),
    text: moved.source.slice(from, moved.at(node.end)),
  };
};

/** What a copied style reads: keyframes of its file and imports. */
const styleNeeds = (
  tree: Tree,
  value: Node,
  imports: ReadonlyMap<string, Needed>,
  clipping: { imports: Map<string, Needed>; keyframes: Map<string, string> },
): Reference[] => {
  const own = boundNames(tree, value);
  const needs = new Set<string>();

  for (const name of referencesIn(tree, [value]).names) {
    if (own.has(name)) {
      continue;
    }

    const needed = imports.get(name);
    const frames = keyframesBody(tree, name);

    if (needed) {
      clipping.imports.set(name, needed);
      needs.add(name);
    } else if (frames === null) {
      if (boundNames(tree, null).has(name)) {
        throw new AreiaError("EDIT_LOCKED", BOUND);
      }
    } else {
      clipping.keyframes.set(name, frames);
      needs.add(name);
    }
  }

  const references: Reference[] = [];

  walk([value], (node) => {
    if (
      node.type === "Identifier" &&
      needs.has(node.name) &&
      isReference(node, tree.parents.get(node))
    ) {
      references.push(referenceAt(tree, node, node.name));
    }
  });

  return references;
};

/** `styles.key` in a local sheet, with its entry. */
const localStyle = (
  tree: Tree,
  sheets: readonly Sheet[],
  node: Node,
): { ref: string; key: string; value: Node } | null => {
  if (
    node.type !== "MemberExpression" ||
    node.computed ||
    node.object.type !== "Identifier" ||
    node.property.type !== "Identifier"
  ) {
    return null;
  }

  const { name } = node.object;
  const sheet = sheets.find((candidate) => candidate.name === name);
  const property = sheet && propertyOf(tree.source, sheet.object, node.property.name);

  return property
    ? {
        key: keyOf(tree.source, property.key),
        ref: sliceOf(tree.source, node),
        value: property.value,
      }
    : null;
};

export const copyElement = (source: string, file: string, start: number): Clipping => {
  const tree = readTree(source);
  const element = elementAt(tree, start);
  const imports = importsOf(tree, file);
  const sheets = sheetsOf(tree);
  const own = boundNames(tree, element);
  const bound = boundNames(tree, null);
  const found: Reference[] = [];
  const styled = new Set<Node>();

  const clipping = {
    imports: new Map<string, Needed>(),
    keyframes: new Map<string, string>(),
    styles: new Map<string, Snippet & { key: string }>(),
  };

  walk([element], (node) => {
    const style = localStyle(tree, sheets, node);

    if (style && node.type === "MemberExpression") {
      styled.add(node.object);
      found.push({ end: node.end, name: style.ref, shorthand: false, start: node.start });

      if (!clipping.styles.has(style.ref)) {
        const needs = styleNeeds(tree, style.value, imports, clipping);

        clipping.styles.set(style.ref, {
          ...snippetOf(source, style.value, needs),
          key: style.key,
        });
      }
    }
  });

  walk([element], (node) => {
    const name = node.type === "Identifier" || node.type === "JSXIdentifier" ? node.name : null;
    const parent = tree.parents.get(node);

    if (
      name === null ||
      styled.has(node) ||
      own.has(name) ||
      (parent?.type === "MemberExpression" && parent.property === node && !parent.computed) ||
      parent?.type === "JSXAttribute" ||
      (node.type === "JSXIdentifier" && /^[a-z]/u.test(name)) ||
      (parent?.type === "Property" && parent.key === node && parent.value !== node)
    ) {
      return;
    }

    const needed = imports.get(name);

    if (needed) {
      found.push(referenceAt(tree, node, name));
      clipping.imports.set(name, needed);
    } else if (bound.has(name)) {
      throw new AreiaError("EDIT_LOCKED", BOUND);
    }
  });

  return {
    ...clipping,
    markup: snippetOf(source, element, found),
    tag: tagName(tree, element),
  };
};

/** The braces of an import of `from` that a named import can join. */
const namedImport = (tree: Tree, file: string, from: string): Span | null => {
  for (const statement of tree.body) {
    if (
      statement.type === "ImportDeclaration" &&
      resolved(file, statement.source.value).from === from
    ) {
      const last = statement.specifiers.findLast((entry) => entry.type === "ImportSpecifier");

      if (last) {
        return last;
      }
    }
  }

  return null;
};

interface Imports {
  /** Each name the markup uses, as the target file knows it. */
  readonly renames: Map<string, string>;
  readonly splices: Splice[];
}

/** The import the pasted markup still lacks, and what names mean there. */
const importsFor = (
  tree: Tree,
  file: string,
  declarations: Declarations,
  clipping: Clipping,
  tag?: string,
): Imports => {
  const present = importsOf(tree, file);
  const taken = [...boundNames(tree, null), ...present.keys()];
  const renames = new Map<string, string>();
  const joined = new Map<Span, string[]>();
  const lines: string[] = [];

  for (const [local, needed] of clipping.imports) {
    // The file's own StyleX import answers for `attrs` and `keyframes`.
    if (needed.from === STYLEX) {
      renames.set(
        local,
        needed.imported === "*"
          ? declarations.callee("attrs").replace(/\.attrs$/u, "")
          : declarations.callee("attrs"),
      );
      continue;
    }

    const same = [...present].find(
      ([, other]) => other.from === needed.from && other.imported === needed.imported,
    );

    if (same) {
      renames.set(local, same[0]);
      continue;
    }

    const name = taggedKey(local, taken, tag);
    taken.push(name);
    renames.set(local, name);

    const module = JSON.stringify(needed.project ? relative(file, needed.from) : needed.from);

    if (needed.imported === null) {
      lines.push(`import ${name} from ${module};`);
    } else if (needed.imported === "*") {
      lines.push(`import * as ${name} from ${module};`);
    } else {
      const alias = needed.imported === name ? name : `${needed.imported} as ${name}`;
      const beside = namedImport(tree, file, needed.from);

      if (beside) {
        joined.set(beside, [...(joined.get(beside) ?? []), alias]);
      } else {
        lines.push(`import { ${alias} } from ${module};`);
      }
    }
  }

  const splices: Splice[] = [...joined].map(([{ end }, aliases]) => ({
    end,
    start: end,
    text: aliases.map((alias) => `, ${alias}`).join(""),
  }));

  const newline = newlineOf(tree.source);
  const last = tree.body.findLast((statement) => statement.type === "ImportDeclaration");

  if (lines.length > 0) {
    splices.push(
      last
        ? { end: last.end, start: last.end, text: lines.map((line) => newline + line).join("") }
        : { end: 0, start: 0, text: lines.join(newline) + newline + newline },
    );
  }

  return { renames, splices } satisfies Imports;
};

/**
 * Copied code with its names rewritten for the file it lands in, its lines
 * ended and indented as they are there. Strings stay as they were.
 */
const written = (
  { references, strings, text }: Snippet,
  names: ReadonlyMap<string, string>,
  newline: string,
  indent: string,
): string => {
  const splices = references.flatMap(({ end, name, shorthand, start }): Splice[] => {
    const next = names.get(name);

    return next === undefined || next === name
      ? []
      : [{ end, start, text: shorthand ? `${name}: ${next}` : next }];
  });

  for (const { 0: found, index } of text.matchAll(/\r?\n/gu)) {
    if (strings.every(({ end, start }) => index < start || index >= end)) {
      const end = index + found.length;
      const blank = /^(?:\r?\n|$)/u.test(text.slice(end));
      splices.push({ end, start: index, text: blank ? newline : newline + indent });
    }
  }

  return splice(text, splices).source;
};

export const pasteElement = (
  source: string,
  file: string,
  clipping: Clipping,
  target: number,
  place: Place,
  options?: EditOptions,
): StructureEdit => {
  const tree = readTree(source);
  const slot = destination(tree, elementAt(tree, target), place, clipping.tag);
  const declarations = new Declarations(tree, options?.tag);
  const newline = newlineOf(source);
  const frames = new Map<string, string>();

  for (const [name, body] of clipping.keyframes) {
    frames.set(name, declarations.keyframes(name, body));
  }

  const { renames, splices: imports } = importsFor(
    tree,
    file,
    declarations,
    clipping,
    options?.tag,
  );

  const names = new Map([...renames, ...frames]);

  for (const [ref, style] of clipping.styles) {
    names.set(
      ref,
      declarations.addStyle(style.key, (indent) => written(style, names, newline, indent)),
    );
  }

  const splices = [
    ...imports,
    ...declarations.splices(),
    ...placement(tree, slot, (indent) => written(clipping.markup, names, newline, indent)),
  ];

  const placed = splice(source, splices);

  return { edits: editsOf(source, splices), source: placed.source, start: placed.marked };
};
