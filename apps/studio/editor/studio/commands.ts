/**
 * Every change to elements and artboards the person asks for, from the
 * toolbar, the layers list, the keyboard, the panel or the canvas. Each one
 * rewrites the source through the document, so it is one undo step that
 * everyone sees.
 */

import { diffToEdits } from "areia/live";
import type { TextEdit } from "areia/live";
import {
  copyElement,
  duplicateElement,
  insertElement,
  moveElement,
  newArtboardSource,
  pasteElement,
  removeElement,
  setStyles,
  writeStyle,
} from "areia/source";
import type {
  ArtboardKind,
  Clipping,
  ElementKind,
  Layer,
  Place,
  StructureEdit,
} from "areia/source";
import type { Artboard } from "areia/stage";

import { freeSpot, identityFor, newArtboard } from "../insert/placement.ts";
import { isContainer } from "../layers/rows.ts";
import type { Anchor, SelectedElement } from "../selection.ts";
import type { ArtboardActions } from "./artboard-form.tsx";
import { locateLayer, pixels, styleValues } from "./model.ts";
import type { SourceModel } from "./model.ts";
import type { Studio } from "./store.ts";
import type { StyleChange } from "./style-groups.tsx";

export interface CommandContext {
  readonly studio: Studio;
  readonly model: SourceModel;
  /** The selected artboard. */
  readonly board: () => Artboard | null;
  /** The selected element, as the sources have it now. */
  readonly element: () => SelectedElement | null;
  /** Send text edits and reload what they touched. */
  readonly apply: (edits: readonly TextEdit[]) => void;
  /** Select the element now at `start`, or nothing. */
  readonly select: (file: string, start: number | null) => void;
  readonly selectBoard: (id: string | null) => void;
  /** Bring a new artboard into view. */
  readonly reveal: (id: string) => void;
  /** Open the text editor on the selected element once it is on screen. */
  readonly typeInto: () => void;
}

/** Kinds that arrive with words to replace. */
const TEXT_KINDS: ReadonlySet<ElementKind> = new Set(["button", "heading", "link", "text"]);

export interface Commands {
  readonly artboard: ArtboardActions & {
    readonly add: (kind: ArtboardKind) => void;
  };
  readonly insert: (kind: ElementKind) => void;
  readonly move: (start: number, to: number, place: Place) => void;
  /** Remove the element at `start`, or the selected element or artboard. */
  readonly remove: (start?: number | null) => void;
  readonly duplicate: () => void;
  readonly copy: () => boolean;
  readonly cut: () => void;
  readonly paste: () => void;
  /** Set or remove properties of the selected element. */
  readonly styles: (change: StyleChange) => void;
  /** One literal of one named style, as the raw list edits it. */
  readonly style: (id: string, property: string, value: string) => void;
  /** Move a positioned element by its left and top; false when it flows. */
  readonly nudge: (dx: number, dy: number) => boolean;
  /** Select the parent element, or nothing from the outermost one. */
  readonly up: () => boolean;
  /** The element of the artboard's own file the selection stands for. */
  readonly ownElement: () => number | null;
}

export const createCommands = (context: CommandContext): Commands => {
  const { studio, model } = context;
  let clipboard: Clipping | null = null;
  /** The copied element, or its last paste: the next copy goes beside it. */
  let twin: Anchor | null = null;
  /** The artboard an element was just deleted from; its own deletion asks first. */
  let spared: string | null = null;

  const sourceOf = (file: string): string => String(studio.state().files.get(file) ?? "");

  /** Make one structural edit; a refusal is said in the header. */
  const edit = (file: string, make: (source: string) => StructureEdit): StructureEdit | null => {
    const before = sourceOf(file);

    try {
      const result = make(before);
      studio.beginDrag();
      context.apply(diffToEdits(file, before, result.source));
      studio.note("");

      return result;
    } catch (error) {
      studio.note(error instanceof Error ? error.message : String(error));

      return null;
    }
  };

  const layers = (): readonly Layer[] => {
    const board = context.board();

    return board ? model.layersOf(studio.state().files, board.file) : [];
  };

  /**
   * The selected element of the artboard's own file: a selection inside a
   * component stands for the element of this artboard that draws it.
   */
  const ownElement = (): number | null => {
    const board = context.board();
    const element = context.element();

    if (!board || !element) {
      return null;
    }

    if (element.file === board.file) {
      return element.source.start;
    }

    const drawn = model
      .drawnBy(studio.state().shown, board.file)
      .find((node) => node.file === element.file && node.start === element.source.start);

    return drawn?.owner ?? null;
  };

  /** Candidate places to insert or paste: inside a container, after selection, else end of board. */
  const placements = (file: string): { start: number; place: Place }[] => {
    const tree = layers();
    const code = sourceOf(file);
    const own = ownElement();
    const found = own === null ? null : locateLayer(tree, own);
    const spots: { start: number; place: Place }[] = [];

    const add = (start: number, place: Place): void => {
      if (!spots.some((entry) => entry.start === start && entry.place === place)) {
        spots.push({ place, start });
      }
    };

    if (found) {
      if (isContainer(found.layer, code)) {
        add(found.layer.start, "inside");
      }

      add(found.layer.start, "after");
    }

    const root = tree.at(-1);

    if (root) {
      add(root.start, tree.length === 1 ? "inside" : "after");
    }

    return spots;
  };

  /** Try each candidate placement in order; report only when every one is refused. */
  const placeEdit = (
    file: string,
    spots: readonly { start: number; place: Place }[],
    make: (source: string, start: number, place: Place) => StructureEdit,
  ): StructureEdit | null => {
    const before = sourceOf(file);
    let refusal: string | null = null;

    for (const spot of spots) {
      try {
        const result = make(before, spot.start, spot.place);
        studio.beginDrag();
        context.apply(diffToEdits(file, before, result.source));
        studio.note("");

        return result;
      } catch (error) {
        refusal = error instanceof Error ? error.message : String(error);
      }
    }

    if (refusal !== null) {
      studio.note(refusal);
    }

    return null;
  };

  const options = () => {
    const tag = studio.tag();

    return tag === undefined ? undefined : { tag };
  };

  const insert = (kind: ElementKind): void => {
    const board = context.board();
    const spots = board ? placements(board.file) : [];

    if (!board || spots.length === 0) {
      studio.note("Select an artboard to insert into.");

      return;
    }

    const result = placeEdit(board.file, spots, (source, start, place) =>
      insertElement(source, kind, start, place, options()),
    );

    if (result) {
      context.select(board.file, result.start);

      if (TEXT_KINDS.has(kind)) {
        context.typeInto();
      }
    }
  };

  const move = (start: number, to: number, place: Place): void => {
    const board = context.board();

    if (!board) {
      return;
    }

    const selected = ownElement();
    const result = edit(board.file, (source) => moveElement(source, start, to, place));

    if (result && selected === start) {
      context.select(board.file, result.start);
    }
  };

  const remove = (start?: number | null): void => {
    const board = context.board();

    if (!board) {
      return;
    }

    const chosen = start === undefined ? ownElement() : start;

    if (chosen === null) {
      if (context.element() !== null) {
        studio.note("This is part of a component. Select the whole component to delete it.");
      } else if (spared === board.id) {
        spared = null;
        studio.note("Press Delete again to delete the artboard.");
      } else {
        removeArtboard(board.id);
      }

      return;
    }

    if (edit(board.file, (source) => removeElement(source, chosen))) {
      spared = board.id;
      context.select(board.file, null);
    }
  };

  const duplicate = (): void => {
    const board = context.board();
    const start = ownElement();

    if (!board || start === null) {
      return;
    }

    const result = edit(board.file, (source) => duplicateElement(source, start, options()));

    if (result) {
      context.select(board.file, result.start);
    }
  };

  const copy = (): boolean => {
    const board = context.board();
    const start = ownElement();

    if (!board || start === null) {
      return false;
    }

    try {
      clipboard = copyElement(sourceOf(board.file), board.file, start);
      twin = studio.anchor(board.file, start);

      return true;
    } catch (error) {
      clipboard = null;
      studio.note(error instanceof Error ? error.message : String(error));

      return false;
    }
  };

  const cut = (): void => {
    if (copy()) {
      remove();
    }
  };

  const paste = (): void => {
    const board = context.board();
    const clipping = clipboard;

    if (!board || !clipping) {
      return;
    }

    const own = ownElement();
    const beside = own !== null && twin?.file === board.file && studio.locate(twin) === own;
    const spots = placements(board.file);

    if (beside) {
      spots.sort((a, b) => Number(b.place === "after") - Number(a.place === "after"));
    }

    const result = placeEdit(board.file, spots, (source, start, place) =>
      pasteElement(source, board.file, clipping, start, place, options()),
    );

    if (result) {
      twin = result.start === null ? null : studio.anchor(board.file, result.start);
      context.select(board.file, result.start);
    }
  };

  const styles = (change: StyleChange): void => {
    const element = context.element();

    if (!element) {
      return;
    }

    const { file } = element;
    const { start } = element.source;
    const result = edit(file, (source) => setStyles(source, start, change, options()));

    if (result) {
      context.select(file, result.start);
    }
  };

  const style = (id: string, property: string, value: string): void => {
    const element = context.element();

    if (!element) {
      return;
    }

    const { file } = element;

    edit(file, (source) => ({
      source: writeStyle(source, id, property, value),
      start: element.source.start,
    }));
  };

  const nudge = (dx: number, dy: number): boolean => {
    const element = context.element();

    if (!element) {
      return false;
    }

    const values = styleValues(sourceOf(element.file), element.source.styles);
    const position = values.get("position")?.value;

    if (position !== "absolute" && position !== "fixed") {
      return false;
    }

    styles({
      left: (pixels(values.get("left")) ?? 0) + dx,
      top: (pixels(values.get("top")) ?? 0) + dy,
    });

    return true;
  };

  const up = (): boolean => {
    const board = context.board();
    const element = context.element();

    if (!board || !element) {
      return false;
    }

    const own = ownElement();

    // From inside a component, the element that draws it comes first.
    if (element.file !== board.file) {
      context.select(board.file, own);

      return true;
    }

    const parent = own === null ? null : (locateLayer(layers(), own)?.parent?.start ?? null);
    context.select(board.file, parent);

    return true;
  };

  const report = (problem: string | null): boolean => {
    if (problem !== null) {
      studio.note(problem);
    }

    return problem === null;
  };

  const addArtboard = (board: Artboard, source: string): void => {
    studio.beginDrag();

    if (report(studio.addArtboard(board, source))) {
      context.selectBoard(board.id);
      context.reveal(board.id);
    }
  };

  const removeArtboard = (id: string): void => {
    studio.beginDrag();

    if (report(studio.removeArtboard(id)) && context.board() === null) {
      context.selectBoard(null);
    }
  };

  const boardOf = (id: string): Artboard | undefined =>
    studio.state().manifest.artboards.find((entry) => entry.id === id);

  return {
    artboard: {
      add: (kind: ArtboardKind): void => {
        const { files, manifest } = studio.state();
        const board = newArtboard(kind, manifest.artboards, files, context.board());
        addArtboard(board, newArtboardSource(kind, board.name));
      },
      address: (id: string, path: string): void => {
        studio.canvas([{ id, op: "set", path: path === "" ? null : path }]);
      },
      duplicate: (id: string): void => {
        const { files, manifest } = studio.state();
        const board = boardOf(id);

        if (!board) {
          return;
        }

        const folder = board.file.split("/").slice(0, -1).join("/") || "pages";
        const identity = identityFor(`${board.name} copy`, folder, manifest.artboards, files);
        const { path, ...rest } = board;

        addArtboard(
          {
            ...rest,
            ...freeSpot(manifest.artboards, board, board),
            file: identity.file,
            id: identity.slug,
            name: identity.name,
            ...(path === undefined ? null : { path: `/${identity.slug}` }),
          },
          String(files.get(board.file) ?? ""),
        );
      },
      length: (id: string, milliseconds: number): void => {
        studio.canvas([{ duration: milliseconds === 0 ? null : milliseconds, id, op: "set" }]);
      },
      remove: removeArtboard,
      rename: (id: string, name: string): void => {
        studio.beginDrag();
        studio.canvas([{ id, name, op: "rename" }]);
      },
      resize: (id: string, width: number, height: number): void => {
        studio.beginDrag();
        studio.canvas([{ height, id, op: "resize", width }]);
      },
    },
    copy,
    cut,
    duplicate,
    insert,
    move,
    nudge,
    ownElement,
    paste,
    remove,
    style,
    styles,
    up,
  };
};
