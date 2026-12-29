/**
 * The studio project: one `Y.Doc` behind everything on the canvas.
 *
 * The store holds a `StudioClient` and derives files, manifest, outline
 * and the compiled project from it. Local edits, canvas moves, undo and
 * redo go through the client; remote updates arrive through its events
 * and take the same path to the screen. Nothing here keeps its own undo
 * stack, revision or rebase queue: the document is the state.
 *
 * The canvas shows the last text that compiled (`renderFiles`, guarded by
 * `setChecker`): a merged or agent-written file that stops parsing keeps
 * its current text for editing, while frames and pictures keep the older
 * build until the repair lands. `note` names the file and the reason.
 */

import { compileEntries } from "areia/compiler";
import type { CompiledProject } from "areia/compiler";
import { StudioClient } from "areia/live";
import type {
  CanvasOp,
  Manifest,
  PresenceView,
  Selection as LiveSelection,
  Shot,
  TextEdit,
} from "areia/live";
import { fillSampleDoc } from "../../sample.ts";
import type { LostText } from "./lost-text.tsx";
import { anchorAt, offsetOf } from "../selection.ts";
import type { Anchor } from "../selection.ts";
import { artboardsForFiles, readManifest } from "areia/live";
import type { FileContent, ProjectFiles } from "areia/project";
import type { Artboard } from "areia/stage";
import { readElements, readTracks } from "areia/source";
import type { SourceElement, Track } from "areia/source";
import { atom } from "ilha";

export interface StudioFile {
  readonly file: string;
  readonly elements: readonly SourceElement[];
  readonly tracks: readonly Track[];
}

const outlineOf = (files: ProjectFiles): StudioFile[] =>
  [...files].flatMap(([path, content]) => {
    if (!path.endsWith(".tsx")) {
      return [];
    }

    try {
      return [
        {
          elements: readElements(String(content)),
          file: path,
          tracks: readTracks(String(content)),
        },
      ];
    } catch {
      return [{ elements: [], file: path, tracks: [] }];
    }
  });

const dataUrl = (path: string, content: FileContent): string => {
  if (!(content instanceof Uint8Array)) {
    const mime = path.endsWith(".svg") ? "image/svg+xml" : "text/plain";

    return `data:${mime};charset=utf-8,${encodeURIComponent(content)}`;
  }

  let binary = "";

  for (const byte of content) {
    binary += String.fromCodePoint(byte);
  }

  return `data:application/octet-stream;base64,${btoa(binary)}`;
};

export interface StudioState {
  /** Current text, as the person edits it. */
  readonly files: ProjectFiles;
  /** What the canvas shows: current text, or the last that compiled. */
  readonly shown: ProjectFiles;
  readonly manifest: Manifest;
  readonly compiled: CompiledProject | null;
  readonly outline: readonly StudioFile[];
  /** The calm line: a refused edit, a broken file, or nothing. */
  readonly note: string;
  readonly undoable: boolean;
  readonly redoable: boolean;
  readonly agentUndoable: boolean;
}

export interface Studio {
  /** Hold the element starting at `start` through later edits. */
  readonly anchor: (file: string, offset: number) => Anchor | null;
  /** Where an anchored element starts now; null once it is gone. */
  readonly locate: (anchor: Anchor) => number | null;
  /** Artboard ids that read any of `files`: only these reload or reshoot. */
  readonly touchedBy: (files: readonly string[]) => string[];
  /**
   * Send text edits through the document. `typed` is the words the person
   * typed, offered to copy if the room leaves the change out. Never rejects.
   */
  readonly text: (edits: readonly TextEdit[], typed?: string) => void;
  /** Send canvas ops through the document. A refusal names why. */
  readonly canvas: (ops: readonly CanvasOp[]) => string | null;
  /** A new artboard and its file, in one undo step. */
  readonly addArtboard: (artboard: Artboard, source: string) => string | null;
  /** Remove an artboard, and its file when nothing else uses it. */
  readonly removeArtboard: (id: string) => string | null;
  /**
   * Apply an outside (agent) text edit: one agent-origin transaction, as a
   * received room update arrives. Remote listeners hear it, so the canvas
   * reloads what it touched. True when anything applied.
   */
  readonly agentText: (edits: readonly TextEdit[]) => boolean;
  /**
   * Apply outside (agent) canvas ops under the agent origin. Null when
   * applied; a refusal names why and changes nothing.
   */
  readonly agentCanvas: (ops: readonly CanvasOp[]) => string | null;
  readonly beginDrag: () => void;
  readonly undo: () => boolean;
  readonly redo: () => boolean;
  readonly undoAgent: () => boolean;
  /** Offer the picture pool to MCP screenshots. */
  readonly provideShots: (provide: (maxBytes: number) => Promise<Shot>) => void;
  /** Tell the room (and other tabs) where the person looks. */
  readonly select: (selection: LiveSelection) => void;
  /** This tab's own connection id, once the room welcomed it; null before. */
  readonly connectionId: () => string | null;
  /** Short per-tab tag in live projects; undefined on the local sample. */
  readonly tag: () => string | undefined;
  /**
   * Surface a frame failure in the header: the document holds no trace of
   * it, so the message sticks past refresh until an edit's own note or an
   * empty clear replaces it.
   */
  readonly note: (message: string) => void;
  readonly presence: () => readonly PresenceView[];
  /** Artboard entries: compile roots only; shared files ride along. */
  readonly assets: (files: ProjectFiles) => ReadonlyMap<string, string>;
  readonly start: (project: string | null) => void;
  readonly state: () => StudioState;
  /** The last version the room announced; -1 before the first sync. */
  readonly version: () => number;
}

interface Session {
  client: StudioClient | null;
  starting: boolean;
  /** The initial fill has landed: later arrivals are edits, the first is loading. */
  filled: boolean;
  /** A frame failure the document cannot see: survives refresh until cleared. */
  frameNote: string;
}

/**
 * The studio document. `project` names a live project (`/p/<name>`), or
 * null for the sample in a local document that never connects, so tests,
 * the benchmark and the demo use the same path as real projects.
 * `arrived` hears genuinely remote files after the state already holds
 * them, so the canvas can reload and reshoot only what they touched.
 * `lost` hears typed words the room left out of the document.
 */
export const useStudio = (
  arrived?: (files: readonly string[]) => void,
  lost?: (lost: LostText) => void,
): Studio => {
  const state = atom.lazy<StudioState>(
    () => ({
      agentUndoable: false,
      compiled: null,
      files: new Map(),
      manifest: { artboards: [], connections: [] },
      note: "",
      outline: [],
      redoable: false,
      shown: new Map(),
      undoable: false,
    }),
    { snapshot: false },
  );

  const present = atom.lazy<readonly PresenceView[]>(() => [], { snapshot: false });
  const opened = atom.lazy(() => false, { snapshot: false });

  // Every render builds a new Studio over this one connection: a plain
  // local would leave later renders' handlers without a document.
  const session = atom.lazy(
    (): Session => ({ client: null, filled: false, frameNote: "", starting: false }),
    { snapshot: false },
  )();

  const current = (): StudioClient => {
    if (session.client === null) {
      throw new Error("the studio started before its document existed");
    }

    return session.client;
  };

  const refresh = (): void => {
    const doc = current();
    const previous = state();

    let { manifest } = previous;
    let note = "";

    try {
      manifest = readManifest(doc.doc);
    } catch (error) {
      note = error instanceof Error ? error.message : String(error);
    }

    const files = new Map<string, FileContent>(doc.view);
    const shown = new Map<string, FileContent>(doc.renderFiles());

    let { compiled } = previous;
    const entries = manifest.artboards.map((artboard) => artboard.file);

    try {
      if (entries.length > 0) {
        compiled = compileEntries(shown, entries, { isolate: true });

        if (note === "" && compiled.errors && compiled.errors.size > 0) {
          note = [...compiled.errors.values()][0] ?? "";
        }
      }
    } catch (error) {
      note = error instanceof Error ? error.message : String(error);
    }

    if (note === "") {
      note = doc.compileNote ?? session.frameNote;
    }

    state.set({
      agentUndoable: doc.canUndoAgent(),
      compiled,
      files,
      manifest,
      note,
      outline: outlineOf(shown),
      redoable: doc.canRedo(),
      shown,
      undoable: doc.canUndo(),
    });
  };

  /** A full-project check for one file's new text: null when it compiles. */
  const checkFile = (file: string, text: string): string | null => {
    const doc = current();

    const files = new Map<string, FileContent>([...doc.view, [file, text]]);

    try {
      const manifest = readManifest(doc.doc);
      const entries = manifest.artboards.map((artboard) => artboard.file);

      const result = compileEntries(files, entries.includes(file) ? entries : [...entries, file], {
        isolate: true,
      });

      return result.errors?.get(file) ?? null;
    } catch (error) {
      return error instanceof Error ? error.message : String(error);
    }
  };

  /**
   * Hear genuinely remote files: the initial fill only sets the state,
   * loading is not an edit, so it promotes nothing and reloads nothing.
   */
  const hear = (files: readonly string[]): void => {
    refresh();

    if (!session.filled) {
      session.filled = true;

      return;
    }

    arrived?.(files);
  };

  const start = (project: string | null): void => {
    if (session.client !== null || session.starting) {
      return;
    }

    if (project === null) {
      const local = new StudioClient("", "", {
        onRemote: (files) => {
          hear(files);
        },
      });

      session.client = local;
      local.setChecker(checkFile);
      local.seed((doc) => {
        fillSampleDoc(doc, Number(new URLSearchParams(window.location.search).get("copies") ?? 0));
      });
      session.filled = true;
      refresh();

      return;
    }

    const name = project;
    session.starting = true;

    // The session cookie rides along on its own; the upgrade either proves
    // it or refuses it, so there is nothing to mint, store or fragment.
    // A close before the first open means the session is gone: after a
    // few, say so instead of reconnecting forever.
    let misses = 0;

    const live = new StudioClient(
      `${window.location.protocol === "https:" ? "wss" : "ws"}://${window.location.host}/studio/live`,
      name,
      {
        onAuthLost: () => {
          // The session died under a working connection: stash anything
          // the server never confirmed, then take the sign-in trip back to
          // this project. Not a reload: the page check remembers a good
          // session for a minute, so a reload could pass, be cut again and
          // loop, while the trip always asks Outer. The stash is per tab
          // and per project, read once at boot below.
          const unsent = live.unsentUpdate();

          if (unsent !== null) {
            try {
              window.sessionStorage.setItem(`studio.unsent.${name}`, unsent);
            } catch {
              state.set({
                ...state(),
                note: "The session ended with unsent changes. Copy your text, then sign in again and reopen the project.",
              });

              return;
            }
          }

          const next = encodeURIComponent(window.location.pathname + window.location.search);
          window.location.assign(`/auth/sign-in?next=${next}`);
        },
        onError: (reason) => {
          state.set({ ...state(), note: reason });
        },
        onLostText: (reason, text) => {
          // The bar that offers the words says why; the header need not repeat it.
          state.set({ ...state(), note: "" });
          lost?.({ reason, text });
        },
        onPresence: (entries) => {
          present.set(entries);
        },
        onRemote: (files) => {
          hear(files);
        },
        onStatus: (status) => {
          if (status === "open") {
            opened.set(true);
            refresh();
          } else if (status === "closed") {
            state.set({
              ...state(),
              note: "The session was refused. Sign in again and reopen the project.",
            });
          } else {
            if (!opened()) {
              misses += 1;
            }

            let note = "Connecting to the live project";

            if (opened()) {
              note = "Reconnecting, your changes are kept";
            } else if (misses > 2) {
              note = "The session was refused. Sign in again and reopen the project.";
            }

            state.set({ ...state(), note });
          }
        },
        onVersion: () => {
          applyStash();
          refresh();
        },
      },
    );

    session.client = live;
    live.setChecker(checkFile);

    // A 4001 under a working connection stashes the unconfirmed update;
    // the sign-in trip lands back here. Apply it after the first sync, when
    // its structs exist, as a local edit, so the normal send path
    // carries it. The key stays until the server confirms everything,
    // so dying earlier retries instead of losing text. Ids are never
    // reused, so a leftover key cannot meet a new project.
    let pendingStash: string | null = null;

    try {
      pendingStash = window.sessionStorage.getItem(`studio.unsent.${name}`);
    } catch {
      pendingStash = null;
    }

    let stashApplied = false;
    let stashTimer: ReturnType<typeof setInterval> | undefined;

    const confirmStash = (): void => {
      if (pendingStash === null) {
        return;
      }

      if (live.unsentUpdate() === null) {
        pendingStash = null;

        if (stashTimer !== undefined) {
          clearInterval(stashTimer);
          stashTimer = undefined;
        }

        try {
          window.sessionStorage.removeItem(`studio.unsent.${name}`);
        } catch {
          // Already gone; finding nothing retries nothing.
        }
      }
    };

    // onVersion fires before the landing update applies, so applying
    // here would pend again; the microtask runs after it lands, when the
    // structs the stash needs are in the document.
    let stashScheduled = false;

    const applyStash = (): void => {
      if (pendingStash === null || stashApplied || stashScheduled) {
        return;
      }

      stashScheduled = true;
      queueMicrotask(() => {
        if (pendingStash === null) {
          return;
        }

        stashApplied = true;
        const stashed = pendingStash;

        if (!live.applyUnsent(stashed)) {
          pendingStash = null;

          try {
            window.sessionStorage.removeItem(`studio.unsent.${name}`);
          } catch {
            // Already gone.
          }

          state.set({
            ...state(),
            note: "Your unsent changes did not apply. Make them again on the version shown.",
          });

          return;
        }

        if (stashTimer === undefined) {
          stashTimer = setInterval(confirmStash, 2000);
        }
      });
    };

    refresh();
    live.connect();
  };

  const settled = (problem: string | null): string | null => {
    if (problem === null) {
      refresh();
    } else {
      state.set({ ...state(), note: problem });
    }

    return problem;
  };

  /** Show what an undo or redo did, or why it left its step alone. */
  const takenBack = (done: boolean): boolean => {
    const note = current().undoNote;

    if (done || note !== null) {
      session.frameNote = note ?? "";
      refresh();
    }

    return done;
  };

  return {
    addArtboard: (artboard: Artboard, source: string): string | null =>
      settled(current().addArtboard({ artboard, source })),
    removeArtboard: (id: string): string | null => settled(current().removeArtboard(id)),
    anchor: (file: string, offset: number): Anchor | null => anchorAt(current().doc, file, offset),
    locate: (anchor: Anchor): number | null => offsetOf(current().doc, anchor),
    assets: (files: ProjectFiles): ReadonlyMap<string, string> => {
      const assets = new Map<string, string>();

      for (const [path, content] of files) {
        if (!path.endsWith(".tsx") && !path.endsWith(".ts") && !path.endsWith(".css")) {
          assets.set(path, dataUrl(path, content));
        }
      }

      return assets;
    },
    beginDrag: () => {
      current().beginDrag();
    },
    canvas: (ops: readonly CanvasOp[]): string | null => settled(current().submitCanvasOps(ops)),
    agentText: (edits: readonly TextEdit[]): boolean => {
      const ok = current().submitAgentEdits(edits);

      if (ok) {
        refresh();
      }

      return ok;
    },
    agentCanvas: (ops: readonly CanvasOp[]): string | null =>
      settled(current().submitAgentCanvasOps(ops)),
    note: (message: string): void => {
      session.frameNote = message;
      refresh();
    },
    connectionId: () => session.client?.connectionId ?? null,
    tag: () => session.client?.tag,
    presence: () => present(),
    provideShots: (provide: (maxBytes: number) => Promise<Shot>) => {
      current().provideShots(provide);
    },
    redo: (): boolean => takenBack(current().redo()),
    select: (selection: LiveSelection) => {
      current().setSelection(selection);
    },
    start,
    state,
    version: (): number => current().currentVersion,
    text: (edits: readonly TextEdit[], typed?: string): void => {
      void current().submitEdits(edits, typed);
      refresh();
    },
    touchedBy: (files: readonly string[]): string[] => artboardsForFiles(state().manifest, files),
    undo: (): boolean => takenBack(current().undo()),
    undoAgent: (): boolean => takenBack(current().undoAgent()),
  };
};
