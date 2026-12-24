/**
 * A parsed file with the way back up from every node, which is what edits of
 * the JSX tree need: what holds an element, and whether it can be moved.
 */
import type {
  Function as OxcFunction,
  JSXChild,
  JSXElement,
  JSXFragment,
  Node,
  Program,
} from "oxc-parser";

import { AreiaError } from "../runtime/error.ts";
import { parseSource, sliceOf, walk } from "./parse.ts";

export interface Tree {
  readonly source: string;
  readonly body: Program["body"];
  /** Every node, in no particular order. */
  readonly nodes: readonly Node[];
  readonly parents: ReadonlyMap<Node, Node>;
  /** Every JSX element by the offset of its `<`. */
  readonly elements: ReadonlyMap<number, JSXElement>;
}

export const readTree = (source: string): Tree => {
  const body = parseSource(source);
  const nodes: Node[] = [];
  const parents = new Map<Node, Node>();
  const elements = new Map<number, JSXElement>();

  walk(body, (node, parent) => {
    nodes.push(node);

    if (parent) {
      parents.set(node, parent);
    }

    if (node.type === "JSXElement") {
      elements.set(node.start, node);
    }
  });

  return { body, elements, nodes, parents, source };
};

export const elementAt = (tree: Tree, start: number): JSXElement => {
  const element = tree.elements.get(start);

  if (element === undefined) {
    throw new AreiaError("EDIT_LOCKED", "That element is no longer in this file. Select it again.");
  }

  return element;
};

export const tagName = ({ source }: Tree, { openingElement }: JSXElement): string =>
  sliceOf(source, openingElement.name);

/** Capitalised and member tags name a component defined elsewhere. */
export const isComponentTag = (tag: string): boolean => /^[A-Z]|\./u.test(tag);

const isJsx = (node: Node | undefined): node is JSXElement | JSXFragment =>
  node?.type === "JSXElement" || node?.type === "JSXFragment";

/** Whether a JSX child renders anything: line breaks and comments do not. */
export const isContent = ({ source }: Tree, child: JSXChild): boolean =>
  !(child.type === "JSXExpressionContainer" && child.expression.type === "JSXEmptyExpression") &&
  !(child.type === "JSXText" && /^\s*\n\s*$/u.test(sliceOf(source, child)));

/**
 * The first thing above `node` that is not markup: the return statement,
 * condition or list callback it was written in. Elements can only move
 * between places that share it, so they keep their variables and conditions.
 */
export const anchorOf = ({ parents }: Tree, node: Node): Node | undefined => {
  let parent = parents.get(node);

  while (isJsx(parent)) {
    parent = parents.get(parent);
  }

  return parent;
};

const LIST_METHODS = new Set(["flatMap", "from", "map"]);

export const isFunction = (
  node: Node,
): node is OxcFunction | Extract<Node, { type: "ArrowFunctionExpression" }> =>
  node.type === "ArrowFunctionExpression" ||
  node.type === "FunctionExpression" ||
  node.type === "FunctionDeclaration";

/** A callback of `.map()` and friends: its markup is written once, shown often. */
const isListCallback = ({ parents }: Tree, node: Node): boolean => {
  const call = parents.get(node);

  return (
    isFunction(node) &&
    call?.type === "CallExpression" &&
    call.callee.type === "MemberExpression" &&
    call.callee.property.type === "Identifier" &&
    LIST_METHODS.has(call.callee.property.name)
  );
};

export const isRepeated = (tree: Tree, node: Node): boolean => {
  let parent = tree.parents.get(node);

  while (parent) {
    if (isListCallback(tree, parent)) {
      return true;
    }

    parent = tree.parents.get(parent);
  }

  return false;
};

/** The element a list callback renders, directly or through `return`. */
const isListItem = (tree: Tree, node: Node): boolean => {
  let parent = tree.parents.get(node);

  while (parent && (parent.type === "ReturnStatement" || parent.type === "BlockStatement")) {
    parent = tree.parents.get(parent);
  }

  return parent !== undefined && isListCallback(tree, parent);
};

/** The only element of fragments around it is as outermost as the fragment. */
const isOnlyRoot = (tree: Tree, element: JSXElement): boolean => {
  let node: Node = element;
  let parent = tree.parents.get(node);

  while (parent?.type === "JSXFragment") {
    if (parent.children.filter((child) => isContent(tree, child)).length > 1) {
      return false;
    }

    node = parent;
    parent = tree.parents.get(node);
  }

  return !isJsx(parent);
};

export const LOCKS = {
  code: "This is built in code, so change it in the code.",
  condition: "This only shows under a condition, so change it in the code.",
  list: "This is the repeated item of a list, so change the list in the code.",
  root: "This is the outermost element, so it cannot be moved or removed.",
} as const;

/** Why an element cannot be moved or removed, or undefined when it can. */
export const lockOf = (tree: Tree, element: JSXElement): string | undefined => {
  const parent = tree.parents.get(element);

  if (isJsx(parent)) {
    return isOnlyRoot(tree, element) ? LOCKS.root : undefined;
  }

  if (parent?.type === "ConditionalExpression" || parent?.type === "LogicalExpression") {
    return LOCKS.condition;
  }

  if (isListItem(tree, element)) {
    return LOCKS.list;
  }

  return parent?.type === "ReturnStatement" || parent?.type === "ArrowFunctionExpression"
    ? LOCKS.root
    : LOCKS.code;
};
