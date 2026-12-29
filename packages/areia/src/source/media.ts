/**
 * Pictures and sounds as elements: insert an `<img>` or the areia `Audio`
 * component for a project file, replace an `<img>`'s file, and read or
 * write the description and the sound's own numbers. Every edit still
 * parses, and a locked element is refused like any other structure edit.
 */
import type { JSXAttribute, JSXElement } from "oxc-parser";

import { AreiaError } from "../runtime/error.ts";
import { resolveImport } from "../project.ts";
import { isStringLiteral, jsxName, readLiteral } from "./parse.ts";
import { Declarations, objectText, taggedKey } from "./sheet.ts";
import type { EditOptions } from "./sheet.ts";
import { editsOf, indentUnitOf, newlineOf, splice } from "./splice.ts";
import type { Splice } from "./splice.ts";
import { destination, placement } from "./structure.ts";
import type { Place, StructureEdit } from "./structure.ts";
import { elementAt, lockOf, readTree, tagName } from "./tree.ts";
import type { Tree } from "./tree.ts";

/** What `insertMedia` puts in: a picture, or a sound through `Audio`. */
export type MediaKind = "image" | "sound";

const AUDIO_MODULE = "areia";

const refuse = (reason: string | undefined): void => {
  if (reason !== undefined) {
    throw new AreiaError("EDIT_LOCKED", reason);
  }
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

/** Every identifier the file binds, so a new import name stays free. */
const takenNames = (tree: Tree): Set<string> =>
  new Set(
    tree.nodes.flatMap((node) =>
      node.type === "Identifier" || node.type === "JSXIdentifier" ? [node.name] : [],
    ),
  );

/** A readable import name from a file's base: `hero-photo-3f2a9c1b.png` is `heroPhoto`. */
const baseName = (path: string): string => {
  const full = path.split("/").at(-1)?.split(".").slice(0, -1).join(".") ?? "";
  const stem = full.replace(/-[0-9a-f]{8}$/u, "");
  const words = stem.split(/[^A-Za-z0-9]+/u).filter((word) => word !== "");
  const [first, ...rest] = words;

  if (first === undefined) {
    return "";
  }

  const name = `${first.toLowerCase()}${rest
    .map((word) => `${word.charAt(0).toUpperCase()}${word.slice(1).toLowerCase()}`)
    .join("")}`;

  return /^[A-Za-z_$]/u.test(name) ? name : `_${name}`;
};

interface MediaImport {
  readonly name: string;
  readonly splices: Splice[];
}

/**
 * The default import `file` reads `path` through: the one it already has,
 * or a new one after its last import under a free readable name.
 */
const mediaImport = (
  tree: Tree,
  file: string,
  path: string,
  fallback: string,
  tag?: string,
): MediaImport => {
  for (const statement of tree.body) {
    if (statement.type !== "ImportDeclaration") {
      continue;
    }

    for (const specifier of statement.specifiers) {
      if (
        specifier.type === "ImportDefaultSpecifier" &&
        resolveImport(
          new Map([
            [file, ""],
            [path, ""],
          ]),
          file,
          statement.source.value,
        ) === path
      ) {
        return { name: specifier.local.name, splices: [] };
      }
    }
  }

  const taken = takenNames(tree);
  const name = taggedKey(baseName(path) || fallback, [...taken], tag);
  const newline = newlineOf(tree.source);
  const last = tree.body.findLast((statement) => statement.type === "ImportDeclaration");
  const line = `import ${name} from ${JSON.stringify(relative(file, path))};`;

  return {
    name,
    splices: [
      last
        ? { end: last.end, start: last.end, text: newline + line }
        : { end: 0, start: 0, text: line + newline + newline },
    ],
  };
};

/**
 * The `Audio` component of the areia runtime: the named import the file
 * already has, joining its braces, or a new import line.
 */
const audioImport = (tree: Tree, tag?: string): MediaImport => {
  for (const statement of tree.body) {
    if (statement.type !== "ImportDeclaration" || statement.source.value !== AUDIO_MODULE) {
      continue;
    }

    for (const specifier of statement.specifiers) {
      if (
        specifier.type === "ImportSpecifier" &&
        specifier.imported.type === "Identifier" &&
        specifier.imported.name === "Audio"
      ) {
        return { name: specifier.local.name, splices: [] };
      }
    }

    const last = statement.specifiers.findLast((entry) => entry.type === "ImportSpecifier");

    if (last) {
      const taken = takenNames(tree);
      const name = taggedKey("Audio", [...taken], tag);
      const alias = name === "Audio" ? "Audio" : `Audio as ${name}`;

      return { name, splices: [{ end: last.end, start: last.end, text: `, ${alias}` }] };
    }
  }

  const taken = takenNames(tree);
  const name = taggedKey("Audio", [...taken], tag);
  const newline = newlineOf(tree.source);
  const last = tree.body.findLast((statement) => statement.type === "ImportDeclaration");
  const alias = name === "Audio" ? "Audio" : `Audio as ${name}`;
  const line = `import { ${alias} } from ${JSON.stringify(AUDIO_MODULE)};`;

  return {
    name,
    splices: [
      last
        ? { end: last.end, start: last.end, text: newline + line }
        : { end: 0, start: 0, text: line + newline + newline },
    ],
  };
};

const IMAGE_STYLE: readonly (readonly [string, string])[] = [
  ["maxWidth", '"100%"'],
  ["height", '"auto"'],
  ["display", '"block"'],
];

/**
 * Add a picture or a sound for the project file at `path`: the import
 * (the file's own when it reads the same file, else a new one under a
 * free readable name) and the element with it. An image fits its frame
 * and keeps its proportions; a sound is the areia `Audio` component.
 */
export const insertMedia = (
  source: string,
  file: string,
  kind: MediaKind,
  path: string,
  target: number,
  place: Place,
  options?: EditOptions,
): StructureEdit => {
  const tree = readTree(source);
  const tag = kind === "image" ? "img" : "Audio";
  const slot = destination(tree, elementAt(tree, target), place, tag);
  const declarations = new Declarations(tree, options?.tag);
  const media = mediaImport(tree, file, path, kind, options?.tag);
  const audio = kind === "sound" ? audioImport(tree, options?.tag) : null;

  let markup: string;

  if (audio) {
    markup = `<${audio.name} src={${media.name}} />`;
  } else {
    const reference = declarations.addStyle("image", (indent) =>
      objectText(IMAGE_STYLE, indent, indentUnitOf(source), newlineOf(source)),
    );

    markup = `<img src={${media.name}} alt="" {...${declarations.callee("attrs")}(${reference})} />`;
  }

  const splices = [
    ...media.splices,
    ...(audio?.splices ?? []),
    ...declarations.splices(),
    ...placement(tree, slot, () => markup),
  ];

  const spliced = splice(source, splices);

  return { edits: editsOf(source, splices), source: spliced.source, start: spliced.marked };
};

/** An element's `src` attribute, or undefined when it names none. */
const srcOf = (element: JSXElement): JSXAttribute | undefined =>
  element.openingElement.attributes.find(
    (attribute): attribute is JSXAttribute =>
      attribute.type === "JSXAttribute" && jsxName(attribute) === "src",
  );

/**
 * Point an existing `<img>` at the project file at `path`: the import (the
 * file's own when it reads the same file, else a new one) and the `src`
 * with it. A locked picture is refused; anything but an `<img>` is not a
 * picture to replace.
 */
export const replaceMedia = (
  source: string,
  file: string,
  start: number,
  path: string,
  options?: EditOptions,
): StructureEdit => {
  const tree = readTree(source);
  const element = elementAt(tree, start);

  if (tagName(tree, element) !== "img") {
    throw new AreiaError("EDIT_LOCKED", "Select a picture to replace its file.");
  }

  refuse(lockOf(tree, element));

  const media = mediaImport(tree, file, path, "image", options?.tag);
  const found = srcOf(element);
  const splices = [...media.splices];
  const at = found?.end ?? element.openingElement.name.end;

  const oldExpression =
    found?.value?.type === "JSXExpressionContainer" && found.value.expression.type === "Identifier"
      ? found.value.expression
      : null;

  if (found?.value === undefined || found?.value === null) {
    const text = ` src={${media.name}}`;
    splices.push({ end: at, mark: text.length, start: at, text });
  } else if (oldExpression === null) {
    const text = `{${media.name}}`;
    splices.push({ end: found.value.end, mark: text.length, start: found.value.start, text });
  } else {
    splices.push({
      end: oldExpression.end,
      start: oldExpression.start,
      text: media.name,
    });
  }

  // The old import served only this picture: with no references left its
  // line leaves too, so the file it named can follow when nothing else
  // reads it.
  if (oldExpression !== null && oldExpression.name !== media.name) {
    dropUnusedImport(
      tree,
      source,
      oldExpression.name,
      oldExpression.start,
      oldExpression.end,
      splices,
    );
  }

  const spliced = splice(source, splices);

  return { edits: editsOf(source, splices), source: spliced.source, start: spliced.marked };
};

/**
 * Drop one now-unused import line, folding in any edit landing inside it
 * (the new import joins the last one), so no edits overlap. Nothing happens
 * when the name is still read or shared its line.
 */
const dropUnusedImport = (
  tree: Tree,
  source: string,
  name: string,
  replacedStart: number,
  replacedEnd: number,
  splices: Splice[],
): void => {
  for (const statement of tree.body) {
    if (statement.type !== "ImportDeclaration" || statement.specifiers.length !== 1) {
      continue;
    }

    const [specifier] = statement.specifiers;

    if (
      (specifier?.type === "ImportDefaultSpecifier" || specifier?.type === "ImportSpecifier") &&
      specifier.local.name === name &&
      ![...tree.nodes].some(
        (node) =>
          (node.type === "Identifier" || node.type === "JSXIdentifier") &&
          node.name === name &&
          (node.start < specifier.start || node.start >= specifier.end) &&
          (node.start < replacedStart || node.start >= replacedEnd),
      )
    ) {
      const end = source[statement.end] === "\n" ? statement.end + 1 : statement.end;
      const inside = splices.filter((edit) => edit.start >= statement.start && edit.end <= end);

      for (const edit of inside) {
        splices.splice(splices.indexOf(edit), 1);
      }

      const text = inside.map((edit) => edit.text).join("");
      splices.push({
        end,
        start: statement.start,
        text: text === "" ? "" : `${text}${newlineOf(source)}`,
      });

      return;
    }
  }
};

/** The module specifier an `<img>` or `Audio` element reads, or null. */
export const mediaSpecifier = (source: string, start: number): string | null => {
  let tree: Tree;

  try {
    tree = readTree(source);
  } catch {
    return null;
  }

  const element = tree.elements.get(start);

  if (element === undefined) {
    return null;
  }

  const tag = tagName(tree, element);

  if (tag !== "img" && tag !== "Audio") {
    return null;
  }

  const found = srcOf(element);

  if (found?.value?.type === "Literal" && isStringLiteral(tree.source, found.value)) {
    return String(found.value.value);
  }

  if (
    found?.value?.type === "JSXExpressionContainer" &&
    found.value.expression.type === "Identifier"
  ) {
    for (const statement of tree.body) {
      if (statement.type !== "ImportDeclaration") {
        continue;
      }

      for (const specifier of statement.specifiers) {
        if (
          (specifier.type === "ImportDefaultSpecifier" || specifier.type === "ImportSpecifier") &&
          specifier.local.name === found.value.expression.name
        ) {
          return statement.source.value;
        }
      }
    }
  }

  return null;
};

/** The file an `<img>` or `Audio` element reads, by its name alone. */
export const mediaName = (source: string, start: number): string | null => {
  const specifier = mediaSpecifier(source, start);

  if (specifier === null) {
    return null;
  }

  const base = specifier.split("/").at(-1);

  return base === undefined || base === "" ? null : base;
};

/** The file name people see: the hash suffix stays out of it. */
export const displayMediaName = (source: string, start: number): string | null => {
  const name = mediaName(source, start);

  return name === null ? null : name.replace(/-[0-9a-f]{8}(?=\.[^.]+$)/u, "");
};

/** An `<img>`'s description, or null when it has none to edit. */
export const readAlt = (source: string, start: number): string | null => {
  let tree: Tree;

  try {
    tree = readTree(source);
  } catch {
    return null;
  }

  const element = tree.elements.get(start);

  if (element === undefined || tagName(tree, element) !== "img") {
    return null;
  }

  const found = element.openingElement.attributes.find(
    (attribute): attribute is JSXAttribute =>
      attribute.type === "JSXAttribute" && jsxName(attribute) === "alt",
  );

  if (found?.value?.type === "Literal" && isStringLiteral(tree.source, found.value)) {
    return String(found.value.value);
  }

  if (
    found?.value?.type === "JSXExpressionContainer" &&
    found.value.expression.type === "Literal" &&
    isStringLiteral(tree.source, found.value.expression)
  ) {
    return String(found.value.expression.value);
  }

  return null;
};

/**
 * Set an `<img>`'s description, adding the attribute when it has none. A
 * locked picture is refused.
 */
export const writeAlt = (source: string, start: number, value: string): StructureEdit => {
  const tree = readTree(source);
  const element = elementAt(tree, start);

  if (tagName(tree, element) !== "img") {
    throw new AreiaError("EDIT_LOCKED", "Select a picture to describe it.");
  }

  refuse(lockOf(tree, element));

  const found = element.openingElement.attributes.find(
    (attribute): attribute is JSXAttribute =>
      attribute.type === "JSXAttribute" && jsxName(attribute) === "alt",
  );

  const at = found?.end ?? element.openingElement.name.end;

  const splices: Splice[] =
    found?.value === undefined || found?.value === null
      ? [
          {
            end: at,
            mark: ` alt={${JSON.stringify(value)}}`.length,
            start: at,
            text: ` alt={${JSON.stringify(value)}}`,
          },
        ]
      : [
          {
            end: found.value.end,
            mark: `{${JSON.stringify(value)}}`.length,
            start: found.value.start,
            text: `{${JSON.stringify(value)}}`,
          },
        ];

  const spliced = splice(source, splices);

  return { edits: editsOf(source, splices), source: spliced.source, start: spliced.marked };
};

/** The sound's own numbers the areia `Audio` component already carries. */
export const AUDIO_PROPS = ["duration", "fadeIn", "fadeOut", "offset", "start", "volume"] as const;

export type AudioProp = (typeof AUDIO_PROPS)[number];

/**
 * The numeric props an `Audio` element already carries: only those get a
 * field, so the inspector never invents timing the component does not use.
 */
export const readAudioProps = (source: string, start: number): Map<string, number> | null => {
  let tree: Tree;

  try {
    tree = readTree(source);
  } catch {
    return null;
  }

  const element = tree.elements.get(start);

  if (element === undefined || tagName(tree, element) !== "Audio") {
    return null;
  }

  const props = new Map<string, number>();

  for (const attribute of element.openingElement.attributes) {
    if (attribute.type !== "JSXAttribute" || attribute.value?.type !== "JSXExpressionContainer") {
      continue;
    }

    const prop = AUDIO_PROPS.find((candidate) => candidate === jsxName(attribute));

    if (prop === undefined) {
      continue;
    }

    const literal = readLiteral(tree.source, attribute.value.expression);

    if (literal !== null && literal.quote === "") {
      props.set(prop, Number(literal.text));
    }
  }

  return props;
};

/**
 * Set one of an `Audio` element's own numbers, adding the prop when the
 * value is new and dropping it when null. A locked sound is refused.
 */
export const writeAudioProp = (
  source: string,
  start: number,
  prop: AudioProp,
  value: number | null,
): StructureEdit => {
  const tree = readTree(source);
  const element = elementAt(tree, start);

  if (tagName(tree, element) !== "Audio") {
    throw new AreiaError("EDIT_LOCKED", "Select a sound to change its playback.");
  }

  refuse(lockOf(tree, element));

  const found = element.openingElement.attributes.find(
    (attribute): attribute is JSXAttribute =>
      attribute.type === "JSXAttribute" && jsxName(attribute) === prop,
  );

  let splices: Splice[];

  if (value === null) {
    if (!found) {
      return { edits: [], source, start };
    }

    const space = /\s*$/u.exec(source.slice(0, found.start))?.[0].length ?? 0;
    splices = [{ end: found.end, start: found.start - space, text: "" }];
  } else if (found?.value === undefined || found?.value === null) {
    const at = found?.end ?? element.openingElement.name.end;
    const text = ` ${prop}={${JSON.stringify(value)}}`;
    splices = [{ end: at, mark: text.length, start: at, text }];
  } else {
    const text = `{${JSON.stringify(value)}}`;
    splices = [{ end: found.value.end, mark: text.length, start: found.value.start, text }];
  }

  const spliced = splice(source, splices);

  return { edits: editsOf(source, splices), source: spliced.source, start: spliced.marked };
};
