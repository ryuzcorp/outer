/**
 * Which artboards become pages, and at which address. Pure, so a dialog
 * can list the pages before anything is built.
 */

import type { Artboard } from "../live/types.ts";
import { AreiaError } from "../runtime/error.ts";

/** What a page takes from its artboard. */
export type PageArtboard = Pick<Artboard, "file" | "name" | "path" | "x" | "y">;

export interface WebsitePage {
  /** The address it answers at. */
  readonly path: string;
  readonly name: string;
  readonly file: string;
}

export interface WebsitePages {
  /** In the order they read on the canvas. */
  readonly pages: readonly WebsitePage[];
  /** What the person should know about the choice made for them, or null. */
  readonly note: string | null;
}

/** One address segment that is a folder name and a URL part alike. */
const SEGMENT = /^[a-z0-9][a-z0-9_-]*$/iu;

const refuse = (message: string): AreiaError => new AreiaError("VALUE_INVALID", message);

/**
 * Every artboard with an address is a page; the others stay out. Without a
 * page at `/`, the first one answers there too.
 */
export const websitePages = (artboards: readonly PageArtboard[]): WebsitePages => {
  const taken = new Map<string, string>();
  const pages: WebsitePage[] = [];

  for (const { file, name, path } of artboards.toSorted((a, b) => a.y - b.y || a.x - b.x)) {
    if (path === undefined) {
      continue;
    }

    const segments = path === "/" ? [] : path.slice(1).split("/");

    if (!path.startsWith("/") || !segments.every((segment) => SEGMENT.test(segment))) {
      throw refuse(
        `"${name}" has the address ${path}, which a website cannot use. Use letters, numbers and dashes.`,
      );
    }

    // Folders that differ only in case are one folder on some systems.
    const other = taken.get(path.toLowerCase());

    if (other !== undefined) {
      throw refuse(
        `"${other}" and "${name}" both have the address ${path}. Give one of them another address.`,
      );
    }

    taken.set(path.toLowerCase(), name);
    pages.push({ file, name, path });
  }

  const [first] = pages;

  if (first === undefined) {
    throw refuse(
      "No artboard is a page yet. Give one a page address, such as /, then export again.",
    );
  }

  if (taken.has("/")) {
    return { note: null, pages };
  }

  return {
    note: `No page has the address /, so "${first.name}" is the front page.`,
    pages: [{ ...first, path: "/" }, ...pages],
  };
};
