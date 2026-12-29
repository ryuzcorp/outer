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

/** An `<img>` or the areia `Audio` component, whatever the import calls it. */
const mediaElement = (
  tree: Tree,
  start: number,
): { readonly element: JSXElement; readonly kind: MediaKind } | null => {
  const element = tree.elements.get(start);

  if (element === undefined) {
    return null;
  }

  const name = tagName(tree, element);

  if (name === "img") {
    return { element, kind: "image" };
  }

  for (const statement of tree.body) {
    if (statement.type !== "ImportDeclaration" || statement.source.value !== AUDIO_MODULE) {
      continue;
    }

    for (const specifier of statement.specifiers) {
      if (
        specifier.type === "ImportSpecifier" &&
        specifier.imported.type === "Identifier" &&
        specifier.imported.name === "Audio" &&
        specifier.local.name === name
      ) {
        return { element, kind: "sound" };
      }
    }
  }

  return null;
};

/** What the element at `start` reads: a picture, a sound, or neither. */
export const mediaKind = (source: string, start: number): MediaKind | null => {
  let tree: Tree;

  try {
    tree = readTree(source);
  } catch {
    return null;
  }

  return mediaElement(tree, start)?.kind ?? null;
};

/** The element's attribute called `name`, or undefined. */
const attrOf = (element: JSXElement, name: string): JSXAttribute | undefined =>
  element.openingElement.attributes.find(
    (attribute): attribute is JSXAttribute =>
      attribute.type === "JSXAttribute" && jsxName(attribute) === name,
  );

/**
 * The splice setting `name` to `{text}`, adding the attribute when the
 * element lacks it. Only the adding splice marks: replacing keeps the
 * person's selection where it was.
 */
const setAttribute = (element: JSXElement, name: string, text: string): Splice => {
  const found = attrOf(element, name);

  if (found?.value === undefined || found?.value === null) {
    const at = found?.end ?? element.openingElement.name.end;
    const insert = ` ${name}={${text}}`;

    return { end: at, mark: insert.length, start: at, text: insert };
  }

  const replace = `{${text}}`;

  return { end: found.value.end, mark: replace.length, start: found.value.start, text: replace };
};

/** A new import line after the last one, or first when there are none. */
const addImport = (tree: Tree, line: string): Splice[] => {
  const newline = newlineOf(tree.source);
  const last = tree.body.findLast((statement) => statement.type === "ImportDeclaration");

  return [
    last
      ? { end: last.end, start: last.end, text: newline + line }
      : { end: 0, start: 0, text: line + newline + newline },
  ];
};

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
  const line = `import ${name} from ${JSON.stringify(relative(file, path))};`;

  return { name, splices: addImport(tree, line) };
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
  const alias = name === "Audio" ? "Audio" : `Audio as ${name}`;
  const line = `import { ${alias} } from ${JSON.stringify(AUDIO_MODULE)};`;

  return { name, splices: addImport(tree, line) };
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

/**
 * Point an existing picture or sound at the project file at `path`: the
 * import (the file's own when it reads the same file, else a new one) and
 * the `src` with it. A locked element is refused.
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

  if (mediaElement(tree, element.start) === null) {
    throw new AreiaError("EDIT_LOCKED", "Select a picture or a sound to replace its file.");
  }

  refuse(lockOf(tree, element));

  const media = mediaImport(tree, file, path, "image", options?.tag);
  const found = attrOf(element, "src");
  const splices = [...media.splices];

  const oldName =
    found?.value?.type === "JSXExpressionContainer" && found.value.expression.type === "Identifier"
      ? found.value.expression
      : null;

  splices.push(setAttribute(element, "src", media.name));

  // The old import served only this element: with no references left its
  // line leaves too, so the file it named can follow when nothing else
  // reads it.
  if (oldName !== null && oldName.name !== media.name) {
    dropUnusedImport(tree, source, oldName.name, oldName.start, oldName.end, splices);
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

  const found = mediaElement(tree, start);

  if (found === null) {
    return null;
  }

  const src = attrOf(found.element, "src");

  if (src?.value?.type === "Literal" && isStringLiteral(tree.source, src.value)) {
    return String(src.value.value);
  }

  if (src?.value?.type === "JSXExpressionContainer" && src.value.expression.type === "Identifier") {
    for (const statement of tree.body) {
      if (statement.type !== "ImportDeclaration") {
        continue;
      }

      for (const specifier of statement.specifiers) {
        if (
          (specifier.type === "ImportDefaultSpecifier" || specifier.type === "ImportSpecifier") &&
          specifier.local.name === src.value.expression.name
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

  const found = mediaElement(tree, start);

  if (found?.kind !== "image") {
    return null;
  }

  const alt = attrOf(found.element, "alt");

  if (alt?.value?.type === "Literal" && isStringLiteral(tree.source, alt.value)) {
    return String(alt.value.value);
  }

  if (
    alt?.value?.type === "JSXExpressionContainer" &&
    alt.value.expression.type === "Literal" &&
    isStringLiteral(tree.source, alt.value.expression)
  ) {
    return String(alt.value.expression.value);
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

  const splices: Splice[] = [setAttribute(element, "alt", JSON.stringify(value))];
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

  const found = mediaElement(tree, start);

  if (found?.kind !== "sound") {
    return null;
  }

  const { element } = found;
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

  if (mediaElement(tree, element.start)?.kind !== "sound") {
    throw new AreiaError("EDIT_LOCKED", "Select a sound to change its playback.");
  }

  refuse(lockOf(tree, element));

  const found = attrOf(element, prop);

  let splices: Splice[];

  if (value === null) {
    if (!found) {
      return { edits: [], source, start };
    }

    const space = /\s*$/u.exec(source.slice(0, found.start))?.[0].length ?? 0;
    splices = [{ end: found.end, start: found.start - space, text: "" }];
  } else {
    splices = [setAttribute(element, prop, JSON.stringify(value))];
  }

  const spliced = splice(source, splices);

  return { edits: editsOf(source, splices), source: spliced.source, start: spliced.marked };
};
