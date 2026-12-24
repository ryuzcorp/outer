/**
 * Which element of an artboard's own file renders each marked node on the
 * canvas. A frame names a node by its mark and copy (document order), and the
 * layers list shows the artboard file's elements; this walks the components
 * the way they render to join the two.
 */
import type { JSXElement, Node } from "oxc-parser";

import { resolveImport } from "../project.ts";
import type { ProjectFiles } from "../project.ts";
import { childNodes, importedNames, moduleOf, sliceOf } from "./parse.ts";
import { declaredAs, renderedBy, topElements } from "./structure.ts";
import { isComponentTag, readTree, tagName } from "./tree.ts";
import type { Tree } from "./tree.ts";

/** One marked node the artboard renders. */
export interface Rendered {
  /** The mark: the file and offset of the element that made the node. */
  readonly file: string;
  readonly start: number;
  /** Which node with this mark, in document order. */
  readonly copy: number;
  /** The element of the artboard's own tree that renders it. */
  readonly owner: number;
  /** The outermost node its owner draws: the boxes that make up the owner. */
  readonly root: boolean;
}

/** `areia` components that mark their own node. */
const TIMED = new Set(["Audio", "Clip"]);

/** A component calling itself stops here. */
const DEPTH = 16;

interface Scope {
  readonly file: string;
  readonly tree: Tree;
  /** Written in the artboard's own tree, so every element owns itself. */
  readonly own: boolean;
  readonly owner: number;
  /** What `{children}` renders here, and where it was written. */
  readonly children: { readonly nodes: readonly Node[]; readonly scope: Scope } | null;
}

interface Walk {
  readonly files: ProjectFiles;
  readonly trees: Map<string, Tree | null>;
  readonly copies: Map<string, number>;
  readonly out: Rendered[];
}

const treeOf = (walk: Walk, file: string): Tree | null => {
  let tree = walk.trees.get(file);

  if (tree === undefined) {
    try {
      tree = readTree(String(walk.files.get(file)));
    } catch {
      tree = null;
    }

    walk.trees.set(file, tree);
  }

  return tree;
};

/** The file and component a tag names, following one import. */
const definitionOf = (
  walk: Walk,
  { file, tree }: Scope,
  tag: string,
): { file: string; tree: Tree; component: Node } | null => {
  for (const statement of tree.body) {
    if (statement.type !== "ImportDeclaration") {
      continue;
    }

    const specifier = statement.specifiers.find((entry) => entry.local.name === tag);

    if (specifier === undefined) {
      continue;
    }

    const module = moduleOf(tree.source, statement.source);
    const target = module.startsWith(".") ? resolveImport(walk.files, file, module) : null;
    const next = target === null ? null : treeOf(walk, target);

    if (target === null || next === null) {
      return null;
    }

    const exported =
      specifier.type === "ImportSpecifier" && specifier.imported.type === "Identifier"
        ? specifier.imported.name
        : null;

    const fallback = next.body.find((entry) => entry.type === "ExportDefaultDeclaration");

    let component: Node | undefined =
      exported === null && fallback?.type === "ExportDefaultDeclaration"
        ? fallback.declaration
        : undefined;

    if (exported !== null) {
      component = declaredAs(next.body, exported);
    } else if (component?.type === "Identifier") {
      component = declaredAs(next.body, component.name);
    }

    return component === undefined ? null : { component, file: target, tree: next };
  }

  const local = declaredAs(tree.body, tag);

  return local === undefined ? null : { component: local, file, tree };
};

/** `{children}` or `{props.children}`. */
const isChildren = ({ tree }: Scope, node: Node): boolean =>
  node.type === "JSXExpressionContainer" &&
  node.expression.type !== "JSXEmptyExpression" &&
  /(?:^|\.)children$/u.test(sliceOf(tree.source, node.expression));

const visit = (walk: Walk, scope: Scope, node: Node, root: boolean, depth: number): void => {
  if (node.type === "JSXElement") {
    element(walk, scope, node, root, depth);
  } else if (scope.children !== null && isChildren(scope, node)) {
    for (const child of scope.children.nodes) {
      visit(walk, scope.children.scope, child, root, depth);
    }
  } else {
    for (const child of childNodes(node)) {
      visit(walk, scope, child, root, depth);
    }
  }
};

const element = (
  walk: Walk,
  scope: Scope,
  node: JSXElement,
  root: boolean,
  depth: number,
): void => {
  const tag = tagName(scope.tree, node);
  const owner = scope.own ? node.start : scope.owner;
  // In the artboard's own tree every element is its own outermost node.
  const outermost = scope.own || root;

  const timed =
    TIMED.has(tag) && importedNames(scope.tree.source, scope.tree.body, "areia").named.has(tag);

  if (!isComponentTag(tag) || timed) {
    const mark = `${scope.file}:${String(node.start)}`;
    const copy = walk.copies.get(mark) ?? 0;
    walk.copies.set(mark, copy + 1);
    walk.out.push({
      copy,
      file: scope.file,
      owner,
      root: outermost,
      start: node.start,
    });

    for (const child of node.children) {
      visit(walk, scope, child, false, depth);
    }

    return;
  }

  const definition = depth < DEPTH ? definitionOf(walk, scope, tag) : null;

  if (definition === null) {
    for (const child of node.children) {
      visit(walk, scope, child, outermost, depth);
    }

    return;
  }

  const inner: Scope = {
    children: { nodes: node.children, scope },
    file: definition.file,
    own: false,
    owner,
    tree: definition.tree,
  };

  for (const value of renderedBy(definition.component)) {
    visit(walk, inner, value, outermost, depth + 1);
  }
};

/** Every marked node `entry`'s default export renders, in document order. */
export const readRendered = (files: ProjectFiles, entry: string): Rendered[] => {
  const walk: Walk = { copies: new Map(), files, out: [], trees: new Map() };
  const tree = treeOf(walk, entry);
  const statement = tree?.body.find((found) => found.type === "ExportDefaultDeclaration");

  if (!tree || statement?.type !== "ExportDefaultDeclaration") {
    return [];
  }

  const component: Node = statement.declaration;

  const values = renderedBy(
    component.type === "Identifier" ? declaredAs(tree.body, component.name) : component,
  );

  const scope: Scope = { children: null, file: entry, own: true, owner: 0, tree };

  for (const node of values.flatMap(topElements).toSorted((a, b) => a.start - b.start)) {
    element(walk, scope, node, true, 0);
  }

  return walk.out;
};
