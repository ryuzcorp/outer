/**
 * Pictures and sounds into the project: pick, drop and paste all end in
 * one function. Each file is sniffed (never trusted by its name), hashed,
 * uploaded by its hash, and then added together with its element in one
 * undoable change. At most three uploads run at once; each refusal is one
 * calm sentence naming the file.
 */
import {
  MAX_MEDIA_BYTES,
  SNIFF_BYTES,
  checkProjectPath,
  diffToEdits,
  formatMedia,
  mediaPath,
  parseMedia,
  sha256Hex,
  sniffMedia,
} from "areia/live";
import { resolveImport } from "areia/project";
import type { MediaRef, MediaType, TextEdit } from "areia/live";
import type { ProjectFiles } from "areia/project";
import { insertMedia, mediaSpecifier, replaceMedia } from "areia/source";
import type { MediaKind } from "areia/source";

import type { FileStep, Studio, UploadJob } from "./store.ts";

/** An SVG stays an ordinary text file: small enough to edit, never media. */
export const SVG_MAX_BYTES = 256 * 1024;

/** At most this many uploads run at once. */
export const UPLOAD_PARALLEL = 3;

let uploadIds = 0;

/** The next upload's id. */
const nextUploadId = (): number => {
  uploadIds += 1;

  return uploadIds;
};

/** The file extension each media type uploads under. */
export const extensionOf: Record<MediaType, string> = {
  "audio/mp4": "m4a",
  "audio/mpeg": "mp3",
  "audio/ogg": "ogg",
  "audio/wav": "wav",
  "image/avif": "avif",
  "image/gif": "gif",
  "image/jpeg": "jpg",
  "image/png": "png",
  "image/webp": "webp",
};

/** What element the bytes become: a picture, or a sound. */
const kindOf = (type: MediaType): MediaKind => (type.startsWith("image/") ? "image" : "sound");

/** A file name from the person's file, readable and safe on every desktop. */
export const safeBase = (name: string): string => {
  const stem = name.split("/").at(-1)?.split("\\").at(-1) ?? "";

  const words = stem
    .replace(/\.[^.]*$/u, "")
    .toLowerCase()
    .split(/[^a-z0-9]+/u)
    .filter((word) => word !== "");

  if (words.length === 0) {
    return "file";
  }

  return (
    words
      .join("-")
      .slice(0, 100)
      .replaceAll(/^-+|-+$/gu, "") || "file"
  );
};

/**
 * A free `media/<base>.<ext>`: safe by `checkProjectPath`, and unique with
 * case folded, so a checkout on macOS or Windows cannot collide either.
 */
export const uniquePath = (files: ProjectFiles, base: string, extension: string): string => {
  const lower = new Set([...files.keys()].map((path) => path.toLowerCase()));
  const taken = [...files.keys()];

  for (let count = 1; ; count += 1) {
    const candidate = `media/${base}${count === 1 ? "" : `-${String(count)}`}.${extension}`;

    if (!lower.has(candidate.toLowerCase()) && checkProjectPath(candidate, taken) === null) {
      return candidate;
    }
  }
};

/** What the first bytes are: the media type, an SVG text, or neither. */
export const sniffKind = (
  bytes: Uint8Array,
): { kind: "media"; type: MediaType } | { kind: "svg" } | null => {
  const type = sniffMedia(bytes.subarray(0, SNIFF_BYTES));

  if (type !== null) {
    return { kind: "media", type };
  }

  const start = new TextDecoder().decode(bytes.subarray(0, 512));

  if (/^\s*(?:<\?xml[^?]*\?>\s*)?<svg[\s>]/iu.test(start)) {
    return { kind: "svg" };
  }

  return null;
};

/** One calm sentence per refusal the contract names. */
const refusalOf = (status: number, name: string, size: number): string => {
  switch (status) {
    case 401: {
      return "Sign in again to upload pictures and sounds.";
    }

    case 403: {
      return "This project does not accept uploads from here.";
    }

    case 404: {
      return "This project is gone. Reopen it and try again.";
    }

    case 409: {
      return `"${name}" changed while uploading. Try again.`;
    }

    case 413: {
      return `"${name}" holds ${(size / 1_000_000).toFixed(1)} MB. Files hold at most 10 MB.`;
    }

    case 415: {
      return "Studio takes PNG, JPEG, GIF, WebP and AVIF pictures, and MP3, M4A, OGG and WAV sounds.";
    }

    case 507: {
      return "The account is full. Delete files or projects, then try again.";
    }

    default: {
      return `Studio refused "${name}". Try again.`;
    }
  }
};

/**
 * PUT the bytes under their hash, with progress. The address holds the
 * project id and the hash only, never project text; the answer is checked
 * against what was sent.
 */
const putMedia = (
  url: string,
  hash: string,
  bytes: Uint8Array<ArrayBuffer>,
  type: MediaType,
  name: string,
  onProgress: (loaded: number, total: number) => void,
): Promise<MediaRef> => {
  const { promise, reject, resolve } = Promise.withResolvers<MediaRef>();
  const request = new XMLHttpRequest();
  request.open("PUT", url);
  request.responseType = "text";

  // Progress in twentieths: every tick redraws the insert bar.
  let shown = -1;
  request.upload.addEventListener("progress", (event: ProgressEvent) => {
    const total = event.lengthComputable ? event.total : bytes.length;
    const bucket = Math.floor((event.loaded / total) * 20);

    if (bucket !== shown) {
      shown = bucket;
      onProgress(event.loaded, total);
    }
  });

  request.addEventListener("load", () => {
    if (request.status !== 200 && request.status !== 201) {
      reject(new Error(refusalOf(request.status, name, bytes.length)));

      return;
    }

    let body: { hash?: unknown; size?: unknown; type?: unknown };

    try {
      // SAFETY: the media routes answer this shape; the checks below refuse anything else.
      body = JSON.parse(request.responseText) as typeof body;
    } catch {
      reject(new Error(`Studio answered oddly for "${name}". Try again.`));

      return;
    }

    if (body.hash !== hash || body.size !== bytes.length || body.type !== type) {
      reject(new Error(`Studio answered oddly for "${name}". Try again.`));

      return;
    }

    resolve({ hash, size: bytes.length, type });
  });

  request.addEventListener("error", () => {
    reject(new Error("The upload did not reach Studio. Try again."));
  });

  request.addEventListener("abort", () => {
    reject(new Error("The upload did not reach Studio. Try again."));
  });

  request.send(bytes);

  return promise;
};

interface Ready {
  readonly name: string;
  readonly kind: MediaKind;
  /** Null for an SVG: an ordinary text file, never media. */
  readonly type: MediaType | null;
  readonly bytes: Uint8Array<ArrayBuffer>;
}

/** The bytes of one file, sniffed and sized, or why not. */
const readyOf = async (file: File): Promise<Ready | { error: string }> => {
  const name = file.name === "" ? "file" : file.name;
  const bytes = new Uint8Array(await file.arrayBuffer());

  if (bytes.length === 0) {
    return { error: `"${name}" is empty.` };
  }

  if (bytes.length > MAX_MEDIA_BYTES) {
    return {
      error: `"${name}" holds ${(bytes.length / 1_000_000).toFixed(1)} MB. Files hold at most 10 MB.`,
    };
  }

  const sniffed = sniffKind(bytes);

  if (sniffed === null) {
    return {
      error: `"${name}" is not a picture or sound Studio takes. PNG, JPEG, GIF, WebP and AVIF pictures, MP3, M4A, OGG and WAV sounds, or an SVG up to 256 KB.`,
    };
  }

  if (sniffed.kind === "svg") {
    if (bytes.length > SVG_MAX_BYTES) {
      return { error: `"${name}" holds more than 256 KB. SVG files stay small text files.` };
    }

    return { bytes, kind: "image", name, type: null };
  }

  return { bytes, kind: kindOf(sniffed.type), name, type: sniffed.type };
};

export interface UploadTarget {
  readonly studio: Studio;
  /** Apply one step and show it; answers why not, or null. */
  readonly apply: (step: FileStep) => string | null;
  /** The artboard the files land on. */
  readonly board: () => { file: string; id: string } | null;
  /**
   * Where elements go in `source`: inside a container, after the
   * selection, else the end. Read from the evolving source, so several
   * files land one after another in a single change.
   */
  readonly spots: (source: string) => { start: number; place: "after" | "before" | "inside" }[];
  readonly select: (file: string, start: number | null) => void;
  readonly tag: () => string | undefined;
}

/** Progress of the run's uploads, for the insert bar: finished ones leave after a breath, refused ones at once. */
interface JobTracker {
  readonly start: (file: File) => {
    readonly id: number;
    readonly report: (loaded: number, total: number) => void;
  };
  readonly finish: (id: number) => void;
  readonly drop: (id: number) => void;
}

const trackJobs = (studio: Studio): JobTracker => {
  const seen = new Map<number, UploadJob>();

  const track = (job: UploadJob): void => {
    seen.set(job.id, job);
    studio.trackUpload(job);
  };

  return {
    drop: (id) => {
      if (seen.delete(id)) {
        studio.dropUpload(id);
      }
    },
    finish: (id) => {
      const job = seen.get(id);

      if (job) {
        track({ ...job, done: true, loaded: job.total });
      }
    },
    start: (file) => {
      const id = nextUploadId();
      const name = file.name || "file";
      const total = file.size;
      track({ done: false, id, loaded: 0, name, total });

      return {
        id,
        report: (loaded, size): void => {
          track({ done: false, id, loaded, name, total: size });
        },
      };
    },
  };
};

/** A file sniffed, hashed and uploaded, waiting for its element and path. */
type Fetched =
  | {
      readonly kind: MediaKind;
      readonly name: string;
      readonly type: MediaType;
      readonly hash: string;
      readonly size: number;
    }
  | {
      readonly kind: MediaKind;
      readonly name: string;
      readonly type: null;
      readonly hash: null;
      readonly bytes: Uint8Array;
    };

/** A media file already naming `hash`, or undefined. */
const pathOf = (files: ProjectFiles, hash: string): string | undefined =>
  [...files].find(([path, content]) => {
    if (content instanceof Uint8Array || !path.startsWith("media/")) {
      return false;
    }

    return parseMedia(path, content)?.hash === hash;
  })?.[0];

/**
 * Sniff, hash and PUT one file, sharing one PUT per bytes. Nothing reads
 * the document here, so text typed meanwhile cannot shift anything.
 */
const fetchFile = async (
  studio: Studio,
  view: ProjectFiles,
  inflight: Map<string, Promise<void>>,
  file: File,
  report: (loaded: number, total: number) => void,
): Promise<{ fetched: Fetched } | { error: string }> => {
  const ready = await readyOf(file);

  if ("error" in ready) {
    return ready;
  }

  if (ready.type === null) {
    return {
      fetched: {
        bytes: ready.bytes,
        hash: null,
        kind: ready.kind,
        name: ready.name,
        type: null,
      },
    };
  }

  const { type } = ready;
  const hash = await sha256Hex(ready.bytes);

  if (pathOf(view, hash) !== undefined) {
    return {
      fetched: { hash, kind: ready.kind, name: ready.name, size: ready.bytes.length, type },
    };
  }

  const waiting = inflight.get(hash);

  if (waiting === undefined) {
    const url = studio.mediaUrl(hash);

    if (url === null) {
      return { error: "Open a project to upload pictures and sounds." };
    }

    const job = (async (): Promise<void> => {
      report(0, ready.bytes.length);
      await putMedia(url, hash, ready.bytes, type, ready.name, report);

      studio.cacheMedia(hash, ready.bytes, type);
    })();

    inflight.set(hash, job);

    try {
      await job;
    } catch (error) {
      return { error: error instanceof Error ? error.message : String(error) };
    } finally {
      inflight.delete(hash);
    }
  } else {
    try {
      await waiting;
    } catch (error) {
      return { error: error instanceof Error ? error.message : String(error) };
    }
  }

  return {
    fetched: { hash, kind: ready.kind, name: ready.name, size: ready.bytes.length, type },
  };
};

/**
 * Where a fetched file lands in the fresh document, adding its line when
 * the bytes are new and reusing the line that already names them.
 */
const resolveFetched = (
  fresh: ProjectFiles,
  adds: Map<string, string>,
  fetched: Fetched,
): string => {
  if (fetched.type === null) {
    const path = uniquePath(new Map([...fresh, ...adds]), safeBase(fetched.name), "svg");

    if (!fresh.has(path)) {
      adds.set(path, new TextDecoder().decode(fetched.bytes));
    }

    return path;
  }

  const named = pathOf(new Map([...fresh, ...adds]), fetched.hash);

  if (named !== undefined) {
    return named;
  }

  const path = mediaPath(
    `media/${safeBase(fetched.name)}.${extensionOf[fetched.type]}`,
    fetched.hash,
  );

  if (!fresh.has(path)) {
    adds.set(path, formatMedia({ hash: fetched.hash, size: fetched.size, type: fetched.type }));
  }

  return path;
};

/**
 * Upload `files` and insert each on the target board, at most three at
 * once: the import (reusing the board file's own for the same bytes) and
 * the element with it. One undo step adds the files and every element;
 * one calm sentence names each file that stayed out.
 */
export const uploadFiles = async (target: UploadTarget, files: readonly File[]): Promise<void> => {
  const { studio } = target;
  const board = target.board();

  if (!board) {
    studio.note("Select an artboard to add it to.");

    return;
  }

  const jobs = trackJobs(studio);
  const start = studio.state().files;
  const tag = target.tag();
  const options = tag === undefined ? undefined : { tag };
  const errors: string[] = [];
  const inflight = new Map<string, Promise<void>>();

  const slots: ({ fetched: Fetched } | { error: string } | undefined)[] = Array.from({
    length: files.length,
  });

  const queue = files.map((file, index) => ({ file, index }));
  const ids: (number | undefined)[] = Array.from({ length: files.length });

  /** One worker: each file only starts once the last one settled. */
  const work = async (): Promise<void> => {
    const next = queue.shift();

    if (next === undefined) {
      return;
    }

    const { file, index } = next;
    const { id, report } = jobs.start(file);
    ids[index] = id;

    try {
      const fetched = await fetchFile(studio, start, inflight, file, report);
      slots[index] = fetched;

      if ("error" in fetched) {
        jobs.drop(id);
      } else {
        jobs.finish(id);
      }
    } catch (error) {
      slots[index] = { error: error instanceof Error ? error.message : String(error) };
      jobs.drop(id);
    }

    return work();
  };

  await Promise.all(Array.from({ length: Math.min(UPLOAD_PARALLEL, queue.length) }, () => work()));

  // Phase two, synchronous: read the document fresh, place every element,
  // apply once. Text typed while the bytes flew shifts nothing.
  const state = studio.state();
  const live = state.manifest.artboards.find((entry) => entry.id === board.id) ?? null;

  if (live === null) {
    studio.note("The artboard is gone.");

    for (const id of ids) {
      if (id !== undefined) {
        jobs.drop(id);
      }
    }

    return;
  }

  const fresh = state.files;
  const adds = new Map<string, string>();
  let source = String(fresh.get(live.file) ?? "");
  // The last file placed: its start is in the final source's coordinates,
  // since nothing lands after it.
  let last: number | null = null;

  for (const [index, slot] of slots.entries()) {
    if (slot === undefined) {
      continue;
    }

    if ("error" in slot) {
      errors.push(slot.error);

      continue;
    }

    const { fetched } = slot;
    const path = resolveFetched(fresh, adds, fetched);

    // The spots come from the evolving source, so every file lands after
    // the ones before it in a single change.
    const spots = target.spots(source);
    let placed = false;
    let refusal = `"${fetched.name}" has nowhere to go on this artboard.`;

    for (const spot of spots) {
      try {
        const edit = insertMedia(
          source,
          live.file,
          fetched.kind,
          path,
          spot.start,
          spot.place,
          options,
        );

        ({ source } = edit);
        last = edit.start;
        placed = true;

        break;
      } catch (error) {
        refusal = error instanceof Error ? error.message : String(error);
      }
    }

    if (!placed) {
      errors.push(refusal);
      adds.delete(path);

      const id = ids[index];

      if (id !== undefined) {
        jobs.drop(id);
      }
    }
  }

  const before = String(fresh.get(live.file) ?? "");

  if (source !== before) {
    const edits: TextEdit[] = diffToEdits(live.file, before, source);
    const create = [...adds].map(([file, text]) => ({ file, text }));
    studio.beginDrag();

    const problem = target.apply({ create, dropUnused: [], edits });

    if (problem === null) {
      target.select(live.file, last);
      studio.note("");
    } else {
      errors.push(problem);
    }
  }

  if (errors.length > 0) {
    studio.note(errors.join(" "));
  }
};

/**
 * Replace the selected picture's file with `file`: uploaded by its hash,
 * then repointed in one undo step. A line never changes: the old file
 * leaves with the same step when nothing else reads it. The element is
 * held by anchor, so text typed or arriving meanwhile cannot move it.
 */
export const replaceUpload = async (
  target: UploadTarget,
  start: number,
  file: File,
): Promise<void> => {
  const { studio } = target;
  const board = target.board();

  if (!board) {
    studio.note("Select an artboard to add it to.");

    return;
  }

  const jobs = trackJobs(studio);
  const { id, report } = jobs.start(file);
  const anchor = studio.anchor(board.file, start);
  let slot: { fetched: Fetched } | { error: string };

  try {
    slot = await fetchFile(studio, studio.state().files, new Map(), file, report);
  } catch (error) {
    slot = { error: error instanceof Error ? error.message : String(error) };
  }

  if ("error" in slot) {
    studio.note(slot.error);
    jobs.drop(id);

    return;
  }

  const { fetched } = slot;

  // Synchronous from here: locate the element where it stands now.
  const state = studio.state();
  const live = state.manifest.artboards.find((entry) => entry.id === board.id) ?? null;

  if (live === null) {
    studio.note("The artboard is gone.");
    jobs.drop(id);

    return;
  }

  const source = String(state.files.get(live.file) ?? "");
  const at = anchor === null ? start : studio.locate(anchor);

  if (at === null) {
    studio.note("The picture was removed while its file was uploading.");
    jobs.drop(id);

    return;
  }

  const oldSpecifier = mediaSpecifier(source, at);

  if (oldSpecifier === null) {
    studio.note("The picture was removed while its file was uploading.");
    jobs.drop(id);

    return;
  }

  const oldPath = resolveImport(new Map(state.files), live.file, oldSpecifier);
  const tag = target.tag();
  const adds = new Map<string, string>();
  const path = resolveFetched(new Map(state.files), adds, fetched);

  let edit;

  try {
    edit = replaceMedia(source, live.file, at, path, tag === undefined ? undefined : { tag });
  } catch (error) {
    studio.note(error instanceof Error ? error.message : String(error));
    jobs.drop(id);

    return;
  }

  const edits: TextEdit[] = [];

  for (const change of edit.edits) {
    edits.push({ ...change, file: live.file });
  }

  studio.beginDrag();

  const problem = target.apply({
    create: [...adds].map(([added, text]) => ({ file: added, text })),
    dropUnused: oldPath === null ? [] : [oldPath],
    edits,
  });

  if (problem === null) {
    target.select(live.file, edit.start);
    studio.note("");
    jobs.finish(id);
  } else {
    studio.note(problem);
    jobs.drop(id);
  }
};

/** The person's file picker: several pictures, or one sound. */
export const chooseFiles = (accept: string, multiple: boolean): Promise<File[]> => {
  const { promise, resolve } = Promise.withResolvers<File[]>();
  const input = document.createElement("input");
  input.type = "file";
  input.accept = accept;
  input.multiple = multiple;

  input.addEventListener("change", () => {
    resolve(input.files === null ? [] : [...input.files]);
    input.remove();
  });

  input.addEventListener("cancel", () => {
    resolve([]);
    input.remove();
  });

  input.click();

  return promise;
};
