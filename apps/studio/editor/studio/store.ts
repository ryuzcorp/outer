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

import { assetsOfEntry, closureOf, compileEntries } from "areia/compiler";
import type { CompiledProject } from "areia/compiler";
import { StudioClient, mediaTypeOf, parseMedia } from "areia/live";
import type {
  CanvasOp,
  Manifest,
  MediaRef,
  PresenceView,
  Selection as LiveSelection,
  Shot,
  TextEdit,
} from "areia/live";
import { MAX_ASSETS, MAX_ASSET_BYTES } from "areia/stage";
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

  return `data:${mediaTypeOf(path) ?? "application/octet-stream"};base64,${btoa(binary)}`;
};

const hexOf = (digest: ArrayBuffer): string =>
  [...new Uint8Array(digest)].map((byte) => byte.toString(16).padStart(2, "0")).join("");

/** Why the bytes never arrived, in the header's words. */
const refusalOf = (status: number | null): string => {
  if (status === 401) {
    return "sign in again to load it";
  }

  if (status === 403) {
    return "this project does not share it here";
  }

  if (status === 404) {
    return "it is gone from the project";
  }

  if (status === 409) {
    return "the bytes do not match their name";
  }

  if (status === null) {
    return "the load did not reach Studio";
  }

  return `Studio answered ${String(status)}`;
};

/** A pause between media retries. */
const sleep = (ms: number): Promise<void> =>
  new Promise((resolve) => {
    setTimeout(resolve, ms);
  });

/** Forget one upload by id; dropping what is already gone changes nothing. */
const dropUpload = (uploads: readonly UploadJob[], id: number): readonly UploadJob[] =>
  uploads.some((held) => held.id === id) ? uploads.filter((held) => held.id !== id) : uploads;

/**
 * Whether one entry's frame may load: past 200 files or 40 MB it keeps
 * its last picture and the header says why — nothing is trimmed away
 * silently. Arithmetic only, so the refresh can ask for every artboard.
 */
const measureAssets = (
  store: Pick<Session, "bytes" | "failed">,
  entry: string,
  files: ProjectFiles,
  compiled: CompiledProject | null,
  label: string,
): AssetMeasure => {
  let count = 0;
  let bytes = 0;
  let complete = true;

  for (const path of entryPaths(entry, files, compiled)) {
    const content = files.get(path);

    if (content === undefined) {
      continue;
    }

    if (content instanceof Uint8Array) {
      count += 1;
      bytes += urlLength(path, content.length);
      continue;
    }

    const ref = parseMedia(path, content);

    if (!ref) {
      // An SVG or other text asset, small enough to build.
      count += 1;
      bytes += urlLength(path, content.length);
      continue;
    }

    const known = store.bytes.get(ref.hash);

    if (known) {
      count += 1;
      bytes += urlLength(path, known.bytes.length);
    } else if (store.failed.has(ref.hash)) {
      // Named in the header; the artboard renders without it.
    } else {
      complete = false;
      count += 1;
      bytes += urlLength(path, ref.size);
    }
  }

  if (count <= MAX_ASSETS && bytes <= MAX_ASSET_BYTES) {
    return { complete, over: null };
  }

  const size = `${(bytes / 1_000_000).toFixed(1)} MB`;

  return {
    complete,
    over:
      `"${label}" brings ${String(count)} files (${size}). ` +
      `A frame holds ${String(MAX_ASSETS)} files and ${String(MAX_ASSET_BYTES / 1_000_000)} MB, ` +
      `so it keeps its last picture until it brings fewer.`,
  };
};

/** Media lines still loading, and the ones that failed with why. */
export interface UnresolvedMedia {
  readonly failed: ReadonlyMap<string, string>;
  readonly pending: readonly string[];
}

const unresolvedMedia = (
  session: Pick<Session, "bytes" | "failed">,
  files: ProjectFiles,
): UnresolvedMedia => {
  const pending: string[] = [];
  const missing = new Map<string, string>();

  for (const [path, ref] of mediaRefs(files)) {
    if (session.bytes.has(ref.hash)) {
      continue;
    }

    const reason = session.failed.get(ref.hash);

    if (reason === undefined) {
      pending.push(path);
    } else {
      missing.set(path, reason);
    }
  }

  return { failed: missing, pending };
};

/** Every media line the document holds, with the path that holds it. */
const mediaRefs = (files: ProjectFiles): [string, MediaRef][] => {
  const refs: [string, MediaRef][] = [];

  for (const [path, content] of files) {
    if (content instanceof Uint8Array) {
      continue;
    }

    const ref = parseMedia(path, content);

    if (ref) {
      refs.push([path, ref]);
    }
  }

  return refs;
};

export interface StudioState {
  /** Current text, as the person edits it. */
  readonly files: ProjectFiles;
  /** The uploads on their way, oldest first; finished ones stay to be read. */
  readonly uploads: readonly UploadJob[];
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

/** New files, text edits, and files to drop when nothing uses them after. */
export interface FileStep {
  readonly create: readonly { readonly file: string; readonly text: string }[];
  readonly dropUnused: readonly string[];
  readonly edits: readonly TextEdit[];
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
  /**
   * One artboard's assets as data URLs: only what its file imports, from
   * the bytes the tab fetched and checked. `complete` is false while its
   * pictures are still loading: the artboard keeps its last picture until
   * they arrive, and reports nothing broken meanwhile. `over` names why
   * a board past the frame's limits keeps its last picture instead.
   */
  readonly assetsFor: (entry: string, files: ProjectFiles) => EntryAssets;
  /**
   * Why the entry cannot be exported right now: its pictures still load,
   * one failed, or it brings more than its frame holds. Null when it may.
   */
  readonly exportBlock: (entry: string) => string | null;
  /** Why the website cannot be exported right now. Null when it may. */
  readonly exportBlockAll: () => string | null;
  /** The address of one hash's bytes: project and hash only, never project text. */
  readonly mediaUrl: (hash: string) => string | null;
  /** Remember uploaded or fetched bytes, checked, for the tab. */
  readonly cacheMedia: (hash: string, bytes: Uint8Array<ArrayBuffer>, type: string) => void;
  /**
   * The files for export, the website, the zip and publishing: media lines
   * stand for their bytes here, so every one of them receives real bytes.
   */
  readonly exportFiles: () => ProjectFiles;
  /** Media lines still loading, and the ones that failed with why. */
  readonly unresolvedMedia: () => UnresolvedMedia;
  /** One media file as a data URL from the tab's checked bytes, or null. */
  readonly mediaDataUrl: (path: string) => string | null;
  /** Note one upload's progress; finished ones show for a breath, oldest first. */
  readonly trackUpload: (job: UploadJob) => void;
  /** Forget an upload: refused and failed files leave the list. */
  readonly dropUpload: (id: number) => void;
  /**
   * New files, removed files and text edits in one undo step. A media
   * line is never rewritten through here, only added whole or removed
   * whole. Answers why not, or null.
   */
  readonly applyFileStep: (step: FileStep) => string | null;
  readonly start: (project: string | null) => void;
  readonly state: () => StudioState;
  /** The last version the room announced; -1 before the first sync. */
  readonly version: () => number;
}

/** Bytes the tab fetched and checked, by their hash. */
export interface MediaBytes {
  readonly bytes: Uint8Array<ArrayBuffer>;
  readonly type: string;
}

/** What the insert bar shows while files are on their way. */
export interface UploadJob {
  readonly id: number;
  readonly name: string;
  readonly loaded: number;
  readonly total: number;
  readonly done: boolean;
}

/** One entry's assets: only it, and whether a frame may load it. */
export interface EntryAssets {
  readonly assets: ReadonlyMap<string, string>;
  /** False while its pictures still load: keep the last picture meanwhile. */
  readonly complete: boolean;
  /** Past the frame's 200 files or 40 MB: why, or null when it loads. */
  readonly over: string | null;
}

/** Whether one entry's frame may load, and why not when it may not. */
export interface AssetMeasure {
  readonly complete: boolean;
  readonly over: string | null;
}

/** The paths one entry's frame would carry: only what it imports. */
const entryPaths = (
  entry: string,
  files: ProjectFiles,
  compiled: CompiledProject | null,
): string[] =>
  compiled === null
    ? [...files.keys()].filter(
        (path) => !path.endsWith(".tsx") && !path.endsWith(".ts") && !path.endsWith(".css"),
      )
    : assetsOfEntry(compiled, entry);

/** What a data URL for `length` bytes at `path` weighs, without building it. */
const urlLength = (path: string, length: number): number => {
  const mime = mediaTypeOf(path) ?? "application/octet-stream";

  return `data:${mime};base64,`.length + 4 * Math.ceil(length / 3);
};

interface Session {
  client: StudioClient | null;
  starting: boolean;
  /** The initial fill has landed: later arrivals are edits, the first is loading. */
  filled: boolean;
  /** A frame failure the document cannot see: survives refresh until cleared. */
  frameNote: string;
  /** The live project behind the document, or null for the local sample. */
  project: string | null;
  readonly bytes: Map<string, MediaBytes>;
  /** Why a hash's bytes never arrived. */
  readonly failed: Map<string, string>;
  readonly inflight: Map<string, Promise<void>>;
  /** A media failure the document cannot see: names the file until it loads. */
  mediaNote: string;
  /** The last complete assets by artboard entry, kept while its bytes load. */
  readonly lastAssets: Map<string, ReadonlyMap<string, string>>;
  /** Which artboards bring more than their frame holds, by entry. */
  readonly limitNotes: Map<string, string>;
  /** Files whose bytes arrived or failed since the last arrival report. */
  readonly settledMedia: Set<string>;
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
      uploads: [],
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
    (): Session => ({
      bytes: new Map(),
      client: null,
      failed: new Map(),
      filled: false,
      frameNote: "",
      inflight: new Map(),
      lastAssets: new Map(),
      limitNotes: new Map(),
      mediaNote: "",
      project: null,
      settledMedia: new Set(),
      starting: false,
    }),
    { snapshot: false },
  )();

  const current = (): StudioClient => {
    if (session.client === null) {
      throw new Error("the studio started before its document existed");
    }

    return session.client;
  };

  /**
   * Fetch one hash's bytes, check their SHA-256, and keep them for the tab.
   * The address holds the project id and the hash only, never project
   * text; the bytes never change under a name, so one check lasts the tab.
   * Arrival reloads what reads the file; while it loads, frames keep their
   * last picture and nothing reports broken.
   */
  const loadMedia = (ref: MediaRef, project: string): void => {
    const { hash } = ref;

    if (session.bytes.has(hash) || session.failed.has(hash) || session.inflight.has(hash)) {
      return;
    }

    const job = (async (): Promise<void> => {
      let status: number | null = null;

      // The bytes never change under a name, so a failure that may heal
      // is worth two more tries; a missing file or a refusal is not.
      /* oxlint-disable eslint/no-await-in-loop -- one attempt at a time: the next runs only when this one fails. */
      for (let attempt = 0; ; attempt += 1) {
        try {
          const response = await fetch(
            `/studio/projects/${encodeURIComponent(project)}/media/${hash}`,
          );

          if (!response.ok) {
            ({ status } = response);

            if ((status >= 400 && status < 500) || attempt >= 2) {
              throw new Error(`media answered ${String(status)}`);
            }

            await sleep(2000);

            continue;
          }

          const bytes = new Uint8Array(await response.arrayBuffer());

          if (hexOf(await crypto.subtle.digest("SHA-256", bytes)) !== hash) {
            status = 409;
            throw new Error("media bytes do not match their hash");
          }

          session.bytes.set(hash, { bytes, type: ref.type });

          break;
        } catch (error) {
          // Only what cannot heal fails fast: a refusal, or bytes that do
          // not match their hash. The unreachable and 5xx try twice more.
          const answered = error instanceof Error && error.message.startsWith("media answered");

          const refusal =
            status === 409 || (answered && status !== null && status >= 400 && status < 500);

          if (refusal || attempt >= 2) {
            if (!session.failed.has(hash)) {
              session.failed.set(hash, refusalOf(status));
            }

            break;
          }

          await sleep(2000);
        }
      }
      /* oxlint-enable eslint/no-await-in-loop */

      session.inflight.delete(hash);

      const touched = mediaRefs(new Map(current().view))
        .filter(([, found]) => found.hash === hash)
        .map(([path]) => path);

      refresh();

      if (session.filled && touched.length > 0) {
        arrived?.(touched);
      }
    })();

    session.inflight.set(hash, job);
  };

  /** Fetch the media lines' bytes, and name the file when they cannot load. */
  const ensureMedia = (shown: ProjectFiles): void => {
    const refs = mediaRefs(shown);

    if (session.project === null) {
      for (const [, { hash }] of refs) {
        if (!session.bytes.has(hash) && !session.failed.has(hash)) {
          session.failed.set(hash, "open a project to load its pictures");
        }
      }
    } else {
      for (const [, ref] of refs) {
        loadMedia(ref, session.project);
      }
    }

    session.mediaNote = "";

    for (const [path, { hash }] of refs) {
      const reason = session.failed.get(hash);

      if (reason !== undefined) {
        session.mediaNote = `"${path}" could not be shown (${reason}). The artboard shows without it.`;
        break;
      }
    }
  };

  /**
   * Name every artboard past its frame's limits, so the header says why it
   * keeps its last picture: nothing is trimmed away silently.
   */
  const noteLimits = (
    manifest: Manifest,
    shown: ProjectFiles,
    compiled: CompiledProject | null,
  ): void => {
    session.limitNotes.clear();

    if (!compiled) {
      return;
    }

    for (const board of manifest.artboards) {
      const { over } = measureAssets(session, board.file, shown, compiled, board.name);

      if (over !== null) {
        session.limitNotes.set(board.file, over);
      }
    }
  };

  const urlAssets = (
    entry: string,
    files: ProjectFiles,
    compiled: CompiledProject | null,
  ): Map<string, string> => {
    const urls = new Map<string, string>();

    for (const path of entryPaths(entry, files, compiled)) {
      const content = files.get(path);

      if (content === undefined) {
        continue;
      }

      const ref = content instanceof Uint8Array ? null : parseMedia(path, content);

      if (!ref) {
        urls.set(path, dataUrl(path, content));
        continue;
      }

      const known = session.bytes.get(ref.hash);

      if (known) {
        urls.set(path, dataUrl(path, known.bytes));
      }
      // Failed or still loading: the caller kept the last picture instead.
    }

    return urls;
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

    ensureMedia(shown);

    noteLimits(manifest, shown, compiled);

    if (note === "") {
      note = doc.compileNote ?? session.frameNote;
    }

    if (note === "" && session.mediaNote !== "") {
      note = session.mediaNote;
    }

    if (note === "") {
      for (const board of manifest.artboards) {
        const limited = session.limitNotes.get(board.file);

        if (limited !== undefined) {
          note = limited;
          break;
        }
      }
    }

    for (const entry of session.lastAssets.keys()) {
      if (!entries.includes(entry)) {
        session.lastAssets.delete(entry);
      }
    }

    state.set({
      agentUndoable: doc.canUndoAgent(),
      compiled,
      files,
      uploads: previous.uploads,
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

    session.project = project;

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
    assetsFor: (entry, files): EntryAssets => {
      const st = state();
      const label = st.manifest.artboards.find((board) => board.file === entry)?.name ?? entry;
      const { complete, over } = measureAssets(session, entry, files, st.compiled, label);

      if (over !== null) {
        return { assets: new Map(), complete, over };
      }

      if (!complete) {
        return { assets: session.lastAssets.get(entry) ?? new Map(), complete, over };
      }

      const urls = urlAssets(entry, files, st.compiled);
      session.lastAssets.set(entry, urls);

      return { assets: urls, complete, over };
    },
    /**
     * Why the entry cannot be exported right now: its pictures still load,
     * one failed, or it brings more than its frame holds. Null when it may.
     */
    exportBlock: (entry): string | null => {
      const st = state();

      if (!st.compiled) {
        return null;
      }

      const label = st.manifest.artboards.find((board) => board.file === entry)?.name ?? entry;
      const { complete, over } = measureAssets(session, entry, st.shown, st.compiled, label);

      if (over !== null) {
        return over;
      }

      if (complete) {
        return null;
      }

      const { failed, pending } = unresolvedMedia(session, st.shown);
      const scoped = new Set(entryPaths(entry, st.shown, st.compiled));
      const [failedPath, reason] = [...failed].find(([path]) => scoped.has(path)) ?? [];
      const waiting = pending.find((path) => scoped.has(path));

      if (failedPath !== undefined) {
        return `"${failedPath}" could not be shown (${reason ?? "it did not load"}).`;
      }

      if (waiting !== undefined) {
        return "Pictures are still loading. Try again in a moment.";
      }

      return null;
    },
    /** Why the website cannot be exported right now. Null when it may. */
    exportBlockAll: (): string | null => {
      const st = state();

      for (const board of st.manifest.artboards) {
        const limited = session.limitNotes.get(board.file);

        if (limited !== undefined) {
          return limited;
        }
      }

      const { failed, pending } = unresolvedMedia(session, st.shown);
      const [failedPath, reason] = [...failed][0] ?? [];

      if (failedPath !== undefined) {
        return `"${failedPath}" could not be shown (${reason ?? "it did not load"}).`;
      }

      if (pending.length > 0) {
        return "Pictures are still loading. Try again in a moment.";
      }

      return null;
    },
    mediaUrl: (hash) =>
      session.project === null
        ? null
        : `/studio/projects/${encodeURIComponent(session.project)}/media/${hash}`,
    cacheMedia: (hash, bytes, type) => {
      session.bytes.set(hash, { bytes, type });
    },
    exportFiles: () => {
      const out = new Map(state().shown);

      for (const [path, ref] of mediaRefs(state().shown)) {
        const known = session.bytes.get(ref.hash);

        if (known) {
          out.set(path, known.bytes);
        }
      }

      return out;
    },
    unresolvedMedia: () => unresolvedMedia(session, state().shown),
    mediaDataUrl: (path) => {
      const content = state().shown.get(path);

      if (content === undefined || content instanceof Uint8Array) {
        return null;
      }

      const ref = parseMedia(path, content);
      const known = ref ? session.bytes.get(ref.hash) : undefined;

      return known ? dataUrl(path, known.bytes) : null;
    },
    applyFileStep: (step) => settled(current().applyFileStep(step)),
    trackUpload: (job) => {
      const rest = state().uploads.filter((held) => held.id !== job.id);
      const active = rest.filter((held) => !held.done);

      state.set({
        ...state(),
        uploads: [...active, ...rest.filter((held) => !held.done).slice(-3), job],
      });

      if (job.done) {
        const { id } = job;

        setTimeout(() => {
          state.set({ ...state(), uploads: dropUpload(state().uploads, id) });
        }, 3000);
      }
    },
    dropUpload: (id) => {
      state.set({ ...state(), uploads: dropUpload(state().uploads, id) });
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
    touchedBy: (files: readonly string[]): string[] => {
      const { compiled, manifest } = state();

      if (!compiled) {
        return artboardsForFiles(manifest, files);
      }

      // What the graph reaches, code and assets alike; a file outside it
      // (the canvas, a deleted file, a file no artboard reads yet) keeps
      // the manifest rule and touches every board.
      const covered = new Set<string>();

      for (const [path, deps] of compiled.graph) {
        covered.add(path);

        for (const dep of deps) {
          covered.add(dep);
        }
      }

      const entries = new Set(manifest.artboards.map((board) => board.file));

      if (files.some((file) => !covered.has(file) && !entries.has(file))) {
        return artboardsForFiles(manifest, files);
      }

      const changed = new Set(files);

      return manifest.artboards
        .filter((board) => closureOf(compiled.graph, board.file).some((file) => changed.has(file)))
        .map((board) => board.id);
    },
    undo: (): boolean => takenBack(current().undo()),
    undoAgent: (): boolean => takenBack(current().undoAgent()),
  };
};
