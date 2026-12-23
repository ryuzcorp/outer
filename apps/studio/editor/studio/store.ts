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
import type { CanvasOp, PresenceView, Selection as LiveSelection, TextEdit } from "areia/live";
import { artboardsForFiles, importManifest, readManifest, textOf } from "areia/live";
import type { FileContent, ProjectFiles } from "areia/project";
import { readElements, readTracks } from "areia/source";
import type { SourceElement, Track } from "areia/source";
import { parseManifest } from "areia/stage";
import type { Manifest } from "areia/stage";
import { Schema } from "effect";
import { atom } from "ilha";

export interface StudioFile {
  readonly file: string;
  readonly elements: readonly SourceElement[];
  readonly tracks: readonly Track[];
}

// SAFETY: with `?raw` every matched file is served as its text, so the glob is a path-to-source map.
/** Raw fixture sources, as the bundler served them. */
const raw = import.meta.glob("./project/**/*", {
  eager: true,
  import: "default",
  query: "?raw",
}) as Record<string, string>;

const fixtureFiles = (): Map<string, string> => {
  const files = new Map<string, string>();

  for (const [path, content] of Object.entries(raw)) {
    files.set(path.replace("./project/", ""), content);
  }

  return files;
};

/** Seed an empty document with the sample project, once. */
const seedSample = (client: StudioClient, copies: number): void => {
  const files = fixtureFiles();

  // SAFETY: JSON.parse returns any; unknown is the honest boundary the manifest parser validates.
  const parsed = parseManifest(JSON.parse(String(files.get("studio.json") ?? "{}")) as unknown);

  files.delete("studio.json");

  const artboards = [...parsed.artboards];

  for (let i = 0; i < copies; i += 1) {
    const source = parsed.artboards[i % parsed.artboards.length];

    if (source) {
      artboards.push({
        ...source,
        id: `${source.id}-copy-${String(i)}`,
        name: `${source.name} (${String(i + 2)})`,
        x: source.x + 13_000 + Math.floor(i / parsed.artboards.length) * 13_000,
      });
    }
  }

  const manifest = { ...parsed, artboards };

  client.seed((doc) => {
    for (const [path, content] of files) {
      textOf(doc, path).insert(0, content);
    }

    importManifest(doc, manifest);
  });
};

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

/** The provisioning answer, carrying the project's bearer token. */
const TokenBody = Schema.Struct({ token: Schema.String });

/** Provision (or open) a live project: the dev entry mints its token. */
const provision = async (name: string): Promise<string | null> => {
  // SAFETY: import.meta.env is untyped in the worker; the value is either a
  // baked-in string or undefined, and both are handled below.
  const setup = import.meta.env.VITE_STUDIO_SETUP_TOKEN as string | undefined;

  const headers = new Headers({ "content-type": "application/json" });

  if (setup !== undefined && setup !== "") {
    headers.set("x-setup-token", setup);
  }

  try {
    const response = await fetch("/studio/projects", {
      body: JSON.stringify({ name }),
      headers,
      method: "POST",
    });

    if (!response.ok) {
      return null;
    }

    // decodeUnknownSync throws on any other shape, and the catch below
    // answers null for all of them.
    return Schema.decodeUnknownSync(TokenBody)(await response.json()).token;
  } catch {
    return null;
  }
};

/** The token rides the fragment, never a server log: move it aside at once. */
const takeFragmentKey = (name: string): string | null => {
  const { hash } = window.location;

  if (!hash.startsWith("#key=")) {
    return null;
  }

  const key = hash.slice("#key=".length);

  try {
    window.sessionStorage.setItem(`studio.key.${name}`, key);
  } catch {
    return null;
  }

  window.history.replaceState(null, "", window.location.pathname + window.location.search);

  return key;
};

const storedKey = (name: string): string | null => {
  try {
    return window.sessionStorage.getItem(`studio.key.${name}`);
  } catch {
    return null;
  }
};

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
  /** Artboard ids that read any of `files`: only these reload or reshoot. */
  readonly touchedBy: (files: readonly string[]) => string[];
  /** Send text edits through the document. Never rejects. */
  readonly text: (edits: readonly TextEdit[]) => void;
  /** Send canvas ops through the document. A refusal names why. */
  readonly canvas: (ops: readonly CanvasOp[]) => string | null;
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
  readonly provideShots: (provide: () => Promise<string>) => void;
  /** Tell the room (and other tabs) where the person looks. */
  readonly select: (selection: LiveSelection) => void;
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
}

/**
 * The studio document. `project` names a live project (`/p/<name>`), or
 * null for the sample in a local document that never connects, so tests,
 * the benchmark and the demo use the same path as real projects.
 * `arrived` hears genuinely remote files after the state already holds
 * them, so the canvas can reload and reshoot only what they touched.
 */
export const useStudio = (arrived?: (files: readonly string[]) => void): Studio => {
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

  let client: StudioClient | null = null;
  let starting = false;
  let seeded = false;
  /** The initial fill has landed: later arrivals are edits, the first is loading. */
  let filled = false;
  /** A frame failure the document cannot see: survives refresh until cleared. */
  let frameNote = "";

  const current = (): StudioClient => {
    if (client === null) {
      throw new Error("the studio started before its document existed");
    }

    return client;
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
        compiled = compileEntries(shown, entries);
      }
    } catch (error) {
      note = error instanceof Error ? error.message : String(error);
    }

    if (note === "") {
      note = doc.compileNote ?? frameNote;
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

      compileEntries(
        files,
        manifest.artboards.map((artboard) => artboard.file),
      );

      return null;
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

    if (!filled) {
      filled = true;

      return;
    }

    arrived?.(files);
  };

  /** Seed a fresh live project with the sample, exactly once. */
  const seedIfEmpty = (): void => {
    const doc = current();

    if (seeded || doc.view.size > 0) {
      return;
    }

    try {
      if (readManifest(doc.doc).artboards.length > 0) {
        return;
      }
    } catch {
      return;
    }

    seeded = true;
    seedSample(doc, 0);
    filled = true;
  };

  const start = (project: string | null): void => {
    if (client !== null || starting) {
      return;
    }

    if (project === null) {
      const local = new StudioClient("", "", "", "editor-1", {
        onRemote: (files) => {
          hear(files);
        },
      });

      client = local;
      local.setChecker(checkFile);
      seedSample(local, Number(new URLSearchParams(window.location.search).get("copies") ?? 0));
      filled = true;
      refresh();

      return;
    }

    const name = project;
    starting = true;

    void (async () => {
      const seen = takeFragmentKey(name) ?? storedKey(name);
      let token = seen;

      if (token === null) {
        token = await provision(name);

        if (token === null) {
          starting = false;

          state.set({
            ...state(),
            note: "This live project needs its key: open it with #key=… in a development build.",
          });

          return;
        }

        try {
          window.sessionStorage.setItem(`studio.key.${name}`, token);
        } catch {
          // A private window forgets the key on reload; the socket below
          // still connects, and a reload asks again.
        }
      }

      // Closes before the first open: the key is missing, stale or the
      // project never provisioned. After a few, say so instead of
      // reconnecting forever.
      let misses = 0;

      const live = new StudioClient(
        `${window.location.protocol === "https:" ? "wss" : "ws"}://${window.location.host}/studio/live`,
        name,
        token,
        "editor-1",
        {
          onError: (reason) => {
            state.set({ ...state(), note: reason });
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
            } else if (status !== "closed") {
              if (!opened()) {
                misses += 1;
              }

              let note = "Connecting to the live project";

              if (opened()) {
                note = "Reconnecting, your changes are kept";
              } else if (misses > 2) {
                note = "The live key was refused. Reopen with a fresh #key=… in the address.";
              }

              state.set({ ...state(), note });
            }
          },
          onVersion: () => {
            seedIfEmpty();
            refresh();
          },
        },
      );

      client = live;
      live.setChecker(checkFile);
      refresh();
      live.connect();
    })();
  };

  return {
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
    canvas: (ops: readonly CanvasOp[]): string | null => {
      const problem = current().submitCanvasOps(ops);

      if (problem === null) {
        refresh();
      } else {
        state.set({ ...state(), note: problem });
      }

      return problem;
    },
    agentText: (edits: readonly TextEdit[]): boolean => {
      const ok = current().submitAgentEdits(edits);

      if (ok) {
        refresh();
      }

      return ok;
    },
    agentCanvas: (ops: readonly CanvasOp[]): string | null => {
      const problem = current().submitAgentCanvasOps(ops);

      if (problem === null) {
        refresh();
      } else {
        state.set({ ...state(), note: problem });
      }

      return problem;
    },
    note: (message: string): void => {
      frameNote = message;
      refresh();
    },
    presence: () => present(),
    provideShots: (provide: () => Promise<string>) => {
      current().provideShots(provide);
    },
    redo: (): boolean => {
      const ok = current().redo();

      if (ok) {
        refresh();
      }

      return ok;
    },
    select: (selection: LiveSelection) => {
      current().setSelection(selection);
    },
    start,
    state,
    text: (edits: readonly TextEdit[]): void => {
      void current().submitEdits(edits);
      refresh();
    },
    touchedBy: (files: readonly string[]): string[] => artboardsForFiles(state().manifest, files),
    undo: (): boolean => {
      const ok = current().undo();

      if (ok) {
        refresh();
      }

      return ok;
    },
    undoAgent: (): boolean => {
      const ok = current().undoAgent();

      if (ok) {
        refresh();
      }

      return ok;
    },
  };
};
