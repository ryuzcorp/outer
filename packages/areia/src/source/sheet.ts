/**
 * The module-level side of an element edit: the `stylex.create` entries,
 * keyframes and imports it needs, and dropping the ones it leaves unused.
 */
import type { Node, ObjectExpression, ObjectProperty, ObjectPropertyKind } from "oxc-parser";

import { createCallees, importedNames, keyOf, sliceOf, walk } from "./parse.ts";
import {
  composeEdits,
  editsOf,
  endsLine,
  indentOf,
  indentUnitOf,
  lineStartOf,
  listRemoval,
  newlineOf,
  splice,
  startsLine,
  statementRemoval,
} from "./splice.ts";
import type { SourceChange, Splice } from "./splice.ts";
import { isFunction, readTree } from "./tree.ts";
import type { Tree } from "./tree.ts";

const STYLEX = "@stylexjs/stylex";

/** Options shared by source edits that may add style, keyframe or import names. */
export interface EditOptions {
  /** Short per-tab tag appended to new names so concurrent authors never collide. */
  readonly tag?: string;
}

/** A top-level `const styles = stylex.create({...})`. */
export interface Sheet {
  readonly name: string;
  readonly object: ObjectExpression;
  readonly statement: Node;
  readonly exported: boolean;
}

export const sheetsOf = ({ body, source }: Tree): Sheet[] => {
  const callees = createCallees(body);

  return body.flatMap((statement) => {
    const exported = statement.type === "ExportNamedDeclaration";
    const declaration = exported ? statement.declaration : statement;

    if (declaration?.type !== "VariableDeclaration") {
      return [];
    }

    return declaration.declarations.flatMap(({ id, init }) => {
      if (id.type !== "Identifier" || init?.type !== "CallExpression") {
        return [];
      }

      const [object] = init.arguments;

      return object?.type === "ObjectExpression" && callees.has(sliceOf(source, init.callee))
        ? [{ exported, name: id.name, object, statement }]
        : [];
    });
  });
};

/** The property `key` of an object; the last one wins, as it does at run time. */
export const propertyOf = (
  source: string,
  object: ObjectExpression,
  key: string,
): ObjectProperty | undefined =>
  object.properties.findLast(
    (property): property is ObjectProperty =>
      property.type === "Property" && keyOf(source, property.key) === key,
  );

export const keysOf = (source: string, object: ObjectExpression): string[] =>
  object.properties.flatMap((property) =>
    property.type === "Property" ? [keyOf(source, property.key)] : [],
  );

/** Whether an identifier reads a binding, rather than naming a key or one. */
export const isReference = (node: Node, parent: Node | undefined): boolean => {
  switch (parent?.type) {
    case "MemberExpression": {
      return parent.computed || parent.property !== node;
    }

    case "Property": {
      return parent.computed || parent.value === node;
    }

    case "ImportSpecifier":
    case "ImportDefaultSpecifier":
    case "ImportNamespaceSpecifier":
    case "JSXAttribute": {
      return false;
    }

    case "VariableDeclarator":
    case "FunctionDeclaration":
    case "FunctionExpression": {
      return parent.id !== node;
    }

    case "JSXMemberExpression": {
      return parent.object === node;
    }

    case "JSXOpeningElement":
    case "JSXClosingElement": {
      return node.type !== "JSXIdentifier" || !/^[a-z]/u.test(node.name);
    }

    default: {
      return true;
    }
  }
};

export interface References {
  /** Every binding read. */
  readonly names: ReadonlySet<string>;
  /** `styles.title`, read by name. */
  readonly members: ReadonlySet<string>;
  /** Bindings also used as a whole, so any member may be read. */
  readonly whole: ReadonlySet<string>;
}

export const referencesIn = (tree: Tree, roots: readonly Node[]): References => {
  const names = new Set<string>();
  const members = new Set<string>();
  const whole = new Set<string>();

  walk(roots, (node) => {
    const parent = tree.parents.get(node);

    if (
      (node.type !== "Identifier" && node.type !== "JSXIdentifier") ||
      !isReference(node, parent)
    ) {
      return;
    }

    names.add(node.name);

    if (
      parent?.type === "MemberExpression" &&
      parent.object === node &&
      !parent.computed &&
      parent.property.type === "Identifier"
    ) {
      members.add(`${node.name}.${parent.property.name}`);
    } else if (
      parent?.type === "VariableDeclarator" &&
      parent.init === node &&
      parent.id.type === "ObjectPattern" &&
      parent.id.properties.every((property) => property.type === "Property")
    ) {
      for (const property of parent.id.properties) {
        if (property.type === "Property") {
          members.add(`${node.name}.${keyOf(tree.source, property.key)}`);
        }
      }
    } else {
      whole.add(node.name);
    }
  });

  return { members, names, whole };
};

/** Everything `node` reads that an edit could leave unused. */
export const usedBy = (tree: Tree, node: Node): Set<string> => {
  const { members, names } = referencesIn(tree, [node]);

  return new Set([...members, ...names]);
};

/** How often each name is bound; a name bound twice is shadowed somewhere. */
const bindingsOf = (tree: Tree): Map<string, number> => {
  const counts = new Map<string, number>();

  const bind = (pattern: Node): void => {
    walk([pattern], (node) => {
      const parent = tree.parents.get(node);

      // `{ styles: local }` binds `local`, not the key.
      if (node.type === "Identifier" && !(parent?.type === "Property" && parent.key === node)) {
        counts.set(node.name, (counts.get(node.name) ?? 0) + 1);
      }
    });
  };

  for (const node of tree.nodes) {
    if (node.type === "VariableDeclarator") {
      bind(node.id);
    } else if (isFunction(node)) {
      for (const param of node.params) {
        bind(param);
      }
    }
  }

  return counts;
};

/** A new object literal, one property to a line. */
export const objectText = (
  entries: readonly (readonly [string, string])[],
  indent: string,
  unit: string,
  newline: string,
): string =>
  entries.length === 0
    ? "{}"
    : `{${newline}${entries.map(([key, value]) => `${indent}${unit}${key}: ${value},${newline}`).join("")}${indent}}`;

/**
 * Add properties at the end of an object. `render` gets the indentation they
 * sit at; `removed` are properties the same edit takes away.
 */
export const appendProperties = (
  source: string,
  object: ObjectExpression,
  render: (indent: string) => readonly string[],
  removed: ReadonlySet<ObjectPropertyKind> = new Set(),
): Splice[] => {
  const newline = newlineOf(source);
  const outer = indentOf(source, object.start);
  const inner = outer + indentUnitOf(source);
  const last = object.properties.findLast((property) => !removed.has(property));
  const close = object.end - 1;

  const lines = (indent: string) =>
    render(indent)
      .map((entry) => `${indent}${entry},${newline}`)
      .join("");

  if (last === undefined && object.properties.length === 0) {
    return source.slice(object.start + 1, close).trim() === ""
      ? [{ end: object.end, start: object.start, text: `{${newline}${lines(inner)}${outer}}` }]
      : [{ end: close, start: close, text: `${newline}${lines(inner)}${outer}` }];
  }

  if (!startsLine(source, close)) {
    // A one-line object stays on its line.
    const comma = last && /^\s*,/u.exec(source.slice(last.end));
    const at = last ? last.end + (comma?.[0].length ?? 0) : close;
    const entries = render(outer).join(", ");

    return [{ end: at, start: at, text: comma || !last ? ` ${entries}` : `, ${entries}` }];
  }

  const indent =
    last && startsLine(source, last.start)
      ? indentOf(source, last.start)
      : outer + indentUnitOf(source);

  const at = lineStartOf(source, close);
  const added: Splice = { end: at, start: at, text: lines(indent) };

  if (!last || /^\s*,/u.test(source.slice(last.end))) {
    return [added];
  }

  // Each new entry brings the comma before it, so two people adding at once
  // leave one between their entries, never two.
  if (endsLine(source, last.end)) {
    const text = render(indent)
      .map((entry) => `,${newline}${indent}${entry}`)
      .join("");

    return [{ end: last.end, start: last.end, text }];
  }

  return [{ end: last.end, start: last.end, text: "," }, added];
};

/** Object text without layout, to tell whether two say the same. */
const compact = (text: string): string => text.replaceAll(/\s+|,(?=\s*\})/gu, "");

/** A style or keyframes body, written for the indentation it lands at. */
type Body = (indent: string) => string;

interface Pending {
  readonly key: string;
  readonly body: Body;
}

/**
 * Collects the declarations one edit adds: style entries, keyframes and the
 * StyleX import. New names never collide with one the file already uses.
 */
export class Declarations {
  readonly sheets: readonly Sheet[];
  private readonly tree: Tree;
  private readonly tag: string;
  private readonly taken: Set<string>;
  private readonly bindings: ReadonlyMap<string, number>;
  private readonly constants: string[] = [];
  private readonly appended = new Map<Sheet, Pending[]>();
  private readonly created: Pending[] = [];
  private createdName: string | null = null;
  private namespace: string | null = null;

  constructor(tree: Tree, tag?: string) {
    this.tree = tree;
    this.tag = cleanTag(tag);
    this.sheets = sheetsOf(tree);
    this.bindings = bindingsOf(tree);
    this.taken = new Set(
      tree.nodes.flatMap((node) =>
        node.type === "Identifier" || node.type === "JSXIdentifier" ? [node.name] : [],
      ),
    );
  }

  /** The local text that calls StyleX's `name`, importing it when needed. */
  callee(name: "attrs" | "create" | "keyframes"): string {
    const { namespaces, named } = importedNames(this.tree.body, STYLEX);
    const [namespace] = namespaces;

    if (namespace !== undefined) {
      return `${namespace}.${name}`;
    }

    const accepted = name === "attrs" ? ["attrs", "props"] : [name];
    const local = [...named].find(([, imported]) => accepted.includes(imported))?.[0];

    if (local !== undefined) {
      return local;
    }

    this.namespace ??= this.freeName("stylex");

    return `${this.namespace}.${name}`;
  }

  /** Whether a sheet's name means that sheet everywhere in the file. */
  isUsable({ name }: Sheet): boolean {
    return this.bindings.get(name) === 1;
  }

  /**
   * Add a style, to `sheet` or else the file's own stylesheet, and answer
   * how to refer to it, like `styles.heading2`.
   */
  addStyle(base: string, body: Body, sheet?: Sheet): string {
    const target =
      sheet ??
      this.sheets.find((candidate) => !candidate.exported && this.isUsable(candidate)) ??
      this.sheets.find((candidate) => this.isUsable(candidate));

    if (target === undefined) {
      this.createdName ??= this.freeName("styles");

      const key = taggedKey(
        base,
        this.created.map((entry) => entry.key),
        this.tag,
      );

      this.created.push({ body, key });

      return `${this.createdName}.${key}`;
    }

    const pending = this.appended.get(target) ?? [];

    const key = taggedKey(
      base,
      [...keysOf(this.tree.source, target.object), ...pending.map((entry) => entry.key)],
      this.tag,
    );

    this.appended.set(target, [...pending, { body, key }]);

    return `${target.name}.${key}`;
  }

  /** Keyframes of this shape: the file's own when it has them, else new ones. */
  keyframes(base: string, body: string): string {
    const callee = this.callee("keyframes");
    const [firstSheet] = this.sheets;

    for (const statement of this.tree.body) {
      if (statement.type !== "VariableDeclaration") {
        continue;
      }

      // Only keyframes declared before every stylesheet can be named in one.
      if (firstSheet && statement.start > firstSheet.statement.start) {
        break;
      }

      for (const { id, init } of statement.declarations) {
        if (
          id.type === "Identifier" &&
          init?.type === "CallExpression" &&
          sliceOf(this.tree.source, init.callee) === callee &&
          init.arguments[0] &&
          compact(sliceOf(this.tree.source, init.arguments[0])) === compact(body) &&
          this.bindings.get(id.name) === 1
        ) {
          return id.name;
        }
      }
    }

    const name = this.freeName(base);
    const newline = newlineOf(this.tree.source);
    this.constants.push(`const ${name} = ${callee}(${body.replaceAll(/\r?\n/gu, newline)});`);

    return name;
  }

  splices(): Splice[] {
    const { body, source } = this.tree;
    const newline = newlineOf(source);
    const unit = indentUnitOf(source);
    const splices: Splice[] = [];

    for (const [sheet, entries] of this.appended) {
      splices.push(
        ...appendProperties(source, sheet.object, (indent) =>
          entries.map((entry) => `${entry.key}: ${entry.body(indent)}`),
        ),
      );
    }

    const statements = [...this.constants];

    if (this.createdName !== null) {
      const object = objectText(
        this.created.map((entry) => [entry.key, entry.body(unit)]),
        "",
        unit,
        newline,
      );

      statements.push(`const ${this.createdName} = ${this.callee("create")}(${object});`);
    }

    const imports = body.filter((statement) => statement.type === "ImportDeclaration");
    const [first] = imports;
    const last = imports.at(-1);

    if (this.namespace !== null) {
      const at = first?.start ?? 0;
      const line = `import * as ${this.namespace} from "${STYLEX}";`;

      splices.push({ end: at, start: at, text: line + newline + (first ? "" : newline) });
    }

    if (statements.length === 0) {
      return splices;
    }

    const block = statements.join(newline + newline);
    const [sheet] = this.sheets;

    if (sheet) {
      const at = lineStartOf(source, sheet.statement.start);
      splices.push({ end: at, start: at, text: block + newline + newline });
    } else if (last) {
      splices.push({ end: last.end, start: last.end, text: newline + newline + block });
    } else {
      splices.push({ end: 0, start: 0, text: block + newline + newline });
    }

    return splices;
  }

  private freeName(base: string): string {
    const name = taggedKey(base, [...this.taken], this.tag);
    this.taken.add(name);

    return name;
  }
}

const cleanTag = (tag?: string): string => (tag ?? "").replaceAll(/[^A-Za-z0-9]/gu, "");

/** `base`, or `base2`, `base3`... when it is taken. */
export const freeKey = (base: string, taken: readonly string[]): string => {
  if (!taken.includes(base)) {
    return base;
  }

  const stem = base.replace(/\d+$/u, "") || base;
  let count = 2;

  while (taken.includes(`${stem}${count}`)) {
    count += 1;
  }

  return `${stem}${count}`;
};

/**
 * A free identifier carrying `tag` when present, so two tabs creating keys
 * against the same base document never choose the same name.
 */
export const taggedKey = (base: string, taken: readonly string[], tag?: string): string => {
  const clean = cleanTag(tag);

  if (clean === "") {
    return freeKey(base, taken);
  }

  const suffix = `_${clean}`;
  const stripped = base.replace(/_\d+$/u, "");
  const stem = stripped.endsWith(suffix) ? stripped : `${base}${suffix}`;

  if (!taken.includes(stem)) {
    return stem;
  }

  let count = 2;

  while (taken.includes(`${stem}_${count}`)) {
    count += 1;
  }

  return `${stem}_${count}`;
};

/** What one pass over a file needs to find the next unused declaration. */
interface Usage {
  readonly tree: Tree;
  readonly references: References;
  readonly sheets: readonly Sheet[];
  /** Calls whose result only matters when something reads it. */
  readonly callees: ReadonlySet<string>;
  /** Top-level names another file may still import. */
  readonly exported: ReadonlySet<string>;
}

/** Top-level `const` names an `export` keeps: another file may import them. */
const exportedOf = (body: readonly Node[]): Set<string> => {
  const exported = new Set<string>();

  for (const statement of body) {
    if (statement.type !== "ExportNamedDeclaration") {
      continue;
    }

    const { declaration } = statement;

    if (declaration?.type === "VariableDeclaration") {
      for (const { id } of declaration.declarations) {
        if (id.type === "Identifier") {
          exported.add(id.name);
        }
      }
    }
  }

  return exported;
};

const usageOf = (tree: Tree): Usage => {
  const { body } = tree;
  const { named, namespaces } = importedNames(body, STYLEX);

  return {
    callees: new Set([
      ...createCallees(body),
      ...namespaces.map((local) => `${local}.keyframes`),
      ...[...named].flatMap(([local, imported]) => (imported === "keyframes" ? [local] : [])),
    ]),
    exported: exportedOf(body),
    references: referencesIn(tree, body),
    sheets: sheetsOf(tree),
    tree,
  };
};

/** A cut, plus the node whose reads it takes away. */
interface Unused {
  readonly cut: Splice;
  readonly gone?: Node;
}

/** `styles.title` when nothing reads it. */
const unusedStyle = ({ references, sheets, tree }: Usage, candidate: string): Unused | null => {
  const [head = "", key = ""] = candidate.split(".");
  const sheet = sheets.find((entry) => entry.name === head && !entry.exported);
  const property = sheet && propertyOf(tree.source, sheet.object, key);

  return property && !references.members.has(candidate) && !references.whole.has(head)
    ? { cut: listRemoval(tree.source, property), gone: property }
    : null;
};

/** Plain data a removed list leaves behind: arrays, objects and literals. */
const isData = (node: Node): boolean => {
  if (node.type === "ArrayExpression" || node.type === "ObjectExpression") {
    return true;
  }

  if (node.type === "TemplateLiteral") {
    return node.expressions.length === 0;
  }

  return node.type === "Literal" && !(node.value instanceof RegExp);
};

/**
 * A top-level plain data `const` named `candidate` that nothing reads and no
 * export keeps. Anything else may run code or cross a file, so it stays.
 */
const unusedData = (
  { exported, tree }: Pick<Usage, "exported" | "tree">,
  statement: Node,
  candidate: string,
): Unused | null => {
  if (
    statement.type !== "VariableDeclaration" ||
    statement.kind !== "const" ||
    statement.declarations.length !== 1
  ) {
    return null;
  }

  const [declaration] = statement.declarations;

  if (declaration?.id.type !== "Identifier" || declaration.id.name !== candidate) {
    return null;
  }

  const { init } = declaration;

  if (init === undefined || init === null || !isData(init) || exported.has(candidate)) {
    return null;
  }

  return { cut: statementRemoval(tree.source, statement), gone: init };
};

/**
 * An import, stylesheet, keyframes or data named `candidate` that nothing
 * reads. Data goes only when it is top-level, plain and unexported: anything
 * else may run code or cross a file, so it stays.
 */
const unusedBinding = (
  { callees, exported, references, sheets, tree }: Usage,
  candidate: string,
): Unused | null => {
  const { body, source } = tree;

  // A stylesheet goes only once it is empty.
  if (
    references.names.has(candidate) ||
    sheets.some((sheet) => sheet.name === candidate && sheet.object.properties.length > 0)
  ) {
    return null;
  }

  for (const statement of body) {
    if (statement.type === "ImportDeclaration") {
      const specifier = statement.specifiers.find((entry) => entry.local.name === candidate);

      if (specifier) {
        const only = statement.specifiers.length === 1;

        return {
          cut: only ? statementRemoval(source, statement) : listRemoval(source, specifier),
        };
      }
    } else if (statement.type === "VariableDeclaration" && statement.declarations.length === 1) {
      const [declaration] = statement.declarations;

      if (
        declaration?.id.type === "Identifier" &&
        declaration.id.name === candidate &&
        declaration.init?.type === "CallExpression" &&
        callees.has(sliceOf(source, declaration.init.callee))
      ) {
        return { cut: statementRemoval(source, statement), gone: declaration.init };
      }

      const data = unusedData({ exported, tree }, statement, candidate);

      if (data !== null) {
        return data;
      }
    }
  }

  return null;
};

/** The next candidate to cut; `candidates` follows what the cut stops reading. */
const nextUnused = (tree: Tree, candidates: Set<string>): Splice | null => {
  const usage = usageOf(tree);

  for (const candidate of candidates) {
    const style = candidate.includes(".");
    const unused = style ? unusedStyle(usage, candidate) : unusedBinding(usage, candidate);

    if (unused === null) {
      continue;
    }

    candidates.delete(candidate);

    for (const name of unused.gone ? usedBy(tree, unused.gone) : []) {
      candidates.add(name);
    }

    // The stylesheet itself may be empty now.
    if (style) {
      candidates.add(candidate.slice(0, candidate.indexOf(".")));
    }

    return unused.cut;
  }

  return null;
};

/** The swept source and where the position to keep is now. */
export interface Swept extends SourceChange {
  readonly at: number;
}

/**
 * Apply `splices`, then remove the styles, keyframes and imports among
 * `candidates` that nothing reads any more, then whatever only those read.
 * `at` follows `keep`, a position of `source`.
 */
export const sweep = (
  source: string,
  splices: readonly Splice[],
  candidates: ReadonlySet<string>,
  keep: number,
): Swept => {
  const pending = new Set(candidates);
  const spliced = splice(source, splices);
  let edits = editsOf(source, splices);
  let current = spliced.source;
  let at = spliced.at(keep);

  for (;;) {
    const cut = pending.size > 0 ? nextUnused(readTree(current), pending) : null;

    if (cut === null) {
      return { at, edits, source: current };
    }

    const next = splice(current, [cut]);
    edits = composeEdits(source, edits, editsOf(current, [cut]));
    current = next.source;
    at = next.at(at);
  }
};
