/**
 * The studio project: files plus a manifest, in through a small interface
 * that matches the canvas/live contract. Local edits mint a `Change` against
 * the current revision; outside edits arrive as a `Change` and are refused
 * when their base has moved on (the server rebases those; this loopback
 * applies them in order, like the bench harness does).
 */

import { compileEntries } from "areia/compiler";
import type { CompiledProject } from "areia/compiler";
import type { FileContent, ProjectFiles } from "areia/project";
import { readElements, readTracks } from "areia/source";
import type { SourceElement, Track } from "areia/source";
import { applyChange, parseManifest } from "areia/stage";
import type { Artboard, Change, Manifest } from "areia/stage";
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
  readonly files: ProjectFiles;
  readonly manifest: Manifest;
  readonly compiled: CompiledProject | null;
  readonly outline: readonly StudioFile[];
  readonly revision: number;
  readonly error: string;
}

/**
 * Load the fixture and compile every artboard entry once. The Change
 * interface is the only way files move afterwards.
 */
const compile = (files: ProjectFiles, manifest: Manifest): CompiledProject =>
  compileEntries(
    files,
    manifest.artboards.map((artboard) => artboard.file),
  );

export const useStudio = (report: (message: string) => void) => {
  const state = atom.lazy<StudioState>(
    () => ({
      compiled: null,
      error: "",
      files: new Map(),
      manifest: { artboards: [], connections: [] },
      outline: [],
      revision: 0,
    }),
    { snapshot: false },
  );

  const commit = (files: ProjectFiles, manifest: Manifest, revision: number): boolean => {
    try {
      const compiled = compile(files, manifest);
      state.set({
        compiled,
        error: "",
        files,
        manifest,
        outline: outlineOf(files),
        revision,
      });

      return true;
    } catch (error) {
      report(error instanceof Error ? error.message : String(error));

      return false;
    }
  };

  return {
    /** Artboard entries: compile roots only; shared files ride along. */
    assets: (files: ProjectFiles): ReadonlyMap<string, string> => {
      const assets = new Map<string, string>();

      for (const [path, content] of files) {
        if (!path.endsWith(".tsx") && !path.endsWith(".ts") && !path.endsWith(".css")) {
          assets.set(path, dataUrl(path, content));
        }
      }

      return assets;
    },

    /** The change this edit produced, for the server to broadcast. */
    edit: (change: Change): Promise<boolean> => {
      try {
        const current = state();
        const next = applyChange(current.files, change);

        return Promise.resolve(commit(next, current.manifest, current.revision + 1));
      } catch (error) {
        report(error instanceof Error ? error.message : String(error));

        return Promise.resolve(false);
      }
    },

    /** An outside change. Refused when its base moved on. */
    receive: (change: Change): Promise<boolean> => {
      try {
        const current = state();

        if (change.base !== current.revision) {
          report(
            `Change ${change.id} is based on ${String(change.base)}, now at ${String(current.revision)}: refused`,
          );

          return Promise.resolve(false);
        }

        const next = applyChange(current.files, change);

        return Promise.resolve(commit(next, current.manifest, current.revision + 1));
      } catch (error) {
        report(error instanceof Error ? error.message : String(error));

        return Promise.resolve(false);
      }
    },

    /**
     * The studio itself. Consumers use this interface, not the hook.
     */

    move: (id: string, x: number, y: number): void => {
      const current = state();

      const artboards = current.manifest.artboards.map((artboard) =>
        artboard.id === id ? { ...artboard, x, y } : artboard,
      );

      state.set({ ...current, manifest: { ...current.manifest, artboards } });
    },

    resize: (id: string, width: number, height: number): void => {
      const current = state();

      const artboards: Artboard[] = current.manifest.artboards.map((artboard) =>
        artboard.id === id ? { ...artboard, height, width } : artboard,
      );

      state.set({ ...current, manifest: { ...current.manifest, artboards } });
    },

    /**
     * Fixture in, matching the contract: files plus a manifest in, Change out.
     * `?copies=N` clones artboards under new ids for load tests; they share
     * the same files, so the compile stays one build.
     */
    start: (): void => {
      const files = fixtureFiles();

      // SAFETY: JSON.parse returns any; unknown is the honest boundary the manifest parser validates.
      const parsed = parseManifest(JSON.parse(String(files.get("studio.json") ?? "{}")) as unknown);

      files.delete("studio.json");

      const copies = Number(new URLSearchParams(window.location.search).get("copies") ?? 0);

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

      if (!commit(files, { ...parsed, artboards }, 0)) {
        state.set({ ...state(), error: "The fixture did not compile." });
      }
    },

    state,
  };
};

export interface Studio {
  readonly assets: (files: ProjectFiles) => ReadonlyMap<string, string>;
  readonly edit: (change: Change) => Promise<boolean>;
  readonly move: (id: string, x: number, y: number) => void;
  readonly receive: (change: Change) => Promise<boolean>;
  readonly resize: (id: string, width: number, height: number) => void;
  readonly start: () => void;
  readonly state: () => StudioState;
}
