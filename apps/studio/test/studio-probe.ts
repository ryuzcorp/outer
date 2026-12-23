/**
 * The test-and-bench handle the studio installs on `window.__studio`.
 * One declaration for every test file: duplicate `__studio` shapes do not
 * merge, so this module owns the type and the tests import it for effect.
 *
 * There is one project state: the Y.Doc. A person's edit is `text` (typing)
 * or `canvas` (a move); an outside edit is `agent` or `agentCanvas`, the
 * same bytes a second StudioClient or a raw Yjs update would land in the
 * document with, under the agent origin so undo accounting matches. Both
 * take the same path to the screen: only artboards that read a changed
 * file reload or take a new picture.
 */
import type { CanvasOp, PresenceView, TextEdit } from "areia/live";

export interface StudioProbe {
  /** The person's typing path: text edits through the document. */
  readonly text: (edits: readonly TextEdit[]) => void;
  /**
   * An outside (agent) text edit, as the room would deliver it: one
   * agent-origin transaction, heard as a remote arrival. True when applied.
   */
  readonly agent: (edits: readonly TextEdit[]) => boolean;
  /** The person's drag path: canvas ops through the document. */
  readonly canvas: (ops: readonly CanvasOp[]) => string | null;
  /**
   * Outside (agent) canvas ops under the agent origin. Null when applied;
   * a refusal names why and changes nothing.
   */
  readonly agentCanvas: (ops: readonly CanvasOp[]) => string | null;
  readonly center: (id: string) => void;
  readonly panTo: (id: string) => void;
  readonly dead: (id: string) => string | null;
  readonly move: (id: string, x: number, y: number) => void;
  readonly hosts: Map<
    string,
    {
      readonly dropped: Record<string, number>;
      readonly lastLoad: Promise<unknown>;
      readonly lastPainted: Promise<unknown>;
      readonly token: string;
      load: (job: {
        artboard: {
          duration: number | null;
          file: string;
          height: number;
          width: number;
        };
        assets: Map<string, string>;
        compiled: {
          assets: readonly string[];
          css: string;
          entry: string;
          modules: Map<string, string>;
        };
        time: number;
      }) => Promise<string>;
      retry: () => void;
      hitTest: (
        x: number,
        y: number,
      ) => Promise<{
        box: {
          height: number;
          width: number;
          x: number;
          y: number;
        } | null;
        copy: number;
        mark: string | null;
      }>;
      snapshot: (
        scale: number,
        width: number,
        height: number,
      ) => Promise<{
        bitmap: ImageBitmap;
        height: number;
        width: number;
      }>;
    }
  >;
  readonly pick: (id: string, x: number, y: number) => Promise<void>;
  readonly note: () => string;
  readonly presence: () => readonly PresenceView[];
  readonly undo: () => boolean;
  readonly redo: () => boolean;
  readonly undoAgent: () => boolean;
  readonly reshot: (id: string) => void;
  readonly unpicture: (id: string) => void;
  /** True when no board is due a picture: the pump is fully settled. */
  readonly quiescent: () => boolean;
  readonly renderCounts: () => { canvas: number; cards: [string, number][] };
  readonly resetRenderCounts: () => void;
  readonly revision: () => number;
  readonly select: (id: string | null) => void;
  readonly visible: () => string[];
  readonly setZoom: (value: number) => void;
  readonly selected: () =>
    | { element: unknown; id: string | null }
    | { element: null; id: string | null };
  readonly shots: () => Map<
    string,
    {
      canvas: HTMLCanvasElement;
      rev: number;
      scale: number;
    }
  >;
  readonly state: () => {
    compiled: {
      css: string;
      entry: string;
      modules: Map<string, string>;
    } | null;
    files: Map<string, unknown>;
    manifest: {
      artboards: {
        file: string;
        height: number;
        id: string;
        width: number;
        x: number;
        y: number;
      }[];
    };
    /** The person has something to undo; false on a fresh load. */
    undoable: boolean;
    /** The agent has done something undoable since this tab opened. */
    agentUndoable: boolean;
  };
}

declare global {
  interface Window {
    __studio: StudioProbe;
  }
}
