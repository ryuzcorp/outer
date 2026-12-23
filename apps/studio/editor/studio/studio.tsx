/**
 * Outer Studio proof: thirty isolated artboards on an infinite canvas.
 *
 * One browser tab shows them all; only the artboards in use run live, the
 * rest are bitmaps. Project code runs in sandboxed frames and reaches the
 * editor only through the typed protocol. The fixture loads through the
 * contract interface: files plus a manifest in, `Change` out.
 *
 * State flows per artboard (see cards.ts): the studio keeps a plain record
 * per board plus the mounted card's handles, the canvas subscribes only to
 * the visible id list, and each card reads its own atoms. Nothing in render
 * reads a shared map, so one picture re-renders one card.
 */

import * as stylex from "@stylexjs/stylex";
import type { CompiledProject } from "areia/compiler";
import { findText, writeStyle, writeText } from "areia/source";
import { liveIds } from "areia/stage";
import type { Artboard, Change, TextEdit } from "areia/stage";
import { colors } from "coatx/tokens.stylex";
import { atom, untrack, watch } from "ilha";

import { stepFrame } from "../math.ts";
import { resolveSelection } from "../selection.ts";
import type { Selection } from "../selection.ts";
import { Transport } from "../transport.tsx";
import { InfiniteCanvas } from "./canvas.tsx";
import type { CardStore, StudioActions, TextDraft } from "./cards.ts";
import { createCardStore, dropCard, syncCard, writeCard } from "./cards.ts";
import type { FrameHost } from "./frames.ts";
import { CELL } from "./grid.ts";
import { RightPanel } from "./panel.tsx";
import { ArtboardShotError } from "./shot-error.ts";
import { SnapshotQueue } from "./snapshot-queue.ts";
import { useStudio } from "./store.ts";
import type { StudioState } from "./store.ts";

/** A component that renders nothing: Transport only reads the composition's size and timing. */
const NullView = (): null => null;

const styles = stylex.create({
  column: {
    display: "flex",
    flexDirection: "column",
    minHeight: 0,
    minWidth: 0,
  },
  header: {
    alignItems: "center",
    display: "flex",
    gap: 12,
    padding: "8px 12px",
  },
  main: { display: "flex", flexGrow: 1, minHeight: 0 },
  name: { color: colors.foreground, fontSize: 15, fontWeight: 700, margin: 0 },
  notice: {
    backgroundColor: "#fef9c3",
    color: "#713f12",
    fontSize: 13,
    padding: "6px 12px",
  },
  // The whole app paints below the pool's picture frames (positioned above
  // at 1% opacity for full-rate compositor paints): opaque everywhere, in
  // any theme and at any window size, so a hidden picture never shows
  // through.
  root: {
    backgroundColor: colors.background,
    boxSizing: "border-box",
    color: colors.foreground,
    display: "flex",
    flexDirection: "column",
    height: "100vh",
    position: "relative",
    zIndex: 1,
  },
  status: { color: colors.mutedForeground, fontSize: 13, marginLeft: 8 },
});

/** Old source to new source, as one `TextEdit`. Null when identical. */
const diffEdit = (file: string, before: string, after: string): TextEdit | null => {
  if (before === after) {
    return null;
  }

  let start = 0;

  while (start < before.length && before[start] === after[start]) {
    start += 1;
  }

  let endBefore = before.length;
  let endAfter = after.length;

  while (endBefore > start && endAfter > start && before[endBefore - 1] === after[endAfter - 1]) {
    endBefore -= 1;
    endAfter -= 1;
  }

  return { end: endBefore, file, insert: after.slice(start, endAfter), start };
};

const splitMark = (
  outline: readonly { file: string; elements: readonly { start: number }[] }[],
  mark: string,
): { file: string; index: number } | null => {
  const colon = mark.lastIndexOf(":");
  const file = mark.slice(0, colon);
  const start = Number(mark.slice(colon + 1));

  const index =
    outline
      .find(({ file: name }) => name === file)
      ?.elements.findIndex((entry) => entry.start === start) ?? -1;

  return Number.isNaN(start) || index === -1 ? null : { file, index };
};

/** World-unit gap between a board and the viewport (0 when overlapping). */
const gapToViewport = (
  board: { x: number; y: number; width: number; height: number },
  viewport: { x: number; y: number; width: number; height: number },
): number => {
  if (viewport.width === 0) {
    return 0;
  }

  const dx = Math.max(
    viewport.x - (board.x + board.width),
    board.x - (viewport.x + viewport.width),
    0,
  );

  const dy = Math.max(
    viewport.y - (board.y + board.height),
    board.y - (viewport.y + viewport.height),
    0,
  );

  return Math.max(dx, dy);
};

/**
 * Bitmap scales, in device pixels per screen pixel: the smallest step that
 * covers the zoomed device pixels, so text stays sharp when idle. Capped at
 * 2: a bitmap is uncompressed, so a 3x picture of a large board is tens of
 * megabytes the card only downscales for display.
 */
const SHOT_STEPS = [1 / 8, 1 / 4, 1 / 2, 1, 2];

const shotScale = (zoom: number): number => {
  const need = window.devicePixelRatio * zoom;

  for (const step of SHOT_STEPS) {
    const scale = Math.min(2, window.devicePixelRatio * step);

    if (scale >= need) {
      return scale;
    }
  }

  return 2;
};

/** True when a capture never painted: fully transparent. A uniform opaque
 * page (an empty-looking first frame) is a valid render, not a race. The
 * caller owns the bitmap; a blank one is closed by the caller, never here. */
const isBlank = (bitmap: ImageBitmap): boolean => {
  const width = 32;
  const height = Math.max(1, Math.round((32 * bitmap.height) / bitmap.width));
  const canvas = document.createElement("canvas");
  canvas.width = width;
  canvas.height = height;
  const context = canvas.getContext("2d");

  if (!context) {
    return false;
  }

  context.drawImage(bitmap, 0, 0, width, height);
  const { data } = context.getImageData(0, 0, width, height);
  let alpha = 0;
  let pixels = 0;

  for (let i = 3; i < data.length; i += 16) {
    alpha += data[i] ?? 0;
    pixels += 1;
  }

  return pixels > 0 && alpha / pixels < 16;
};

/** The bitmap's pixels move into the canvas, which stays usable for good. */
const pictureOf = (bitmap: ImageBitmap): HTMLCanvasElement => {
  const canvas = document.createElement("canvas");
  canvas.dataset["picture"] = "";
  canvas.width = bitmap.width;
  canvas.height = bitmap.height;
  canvas.style.cssText = "display:block;width:100%;height:100%;";
  canvas.getContext("bitmaprenderer")?.transferFromImageBitmap(bitmap);

  return canvas;
};

interface UndoEntry {
  readonly label: string;
  readonly edits: readonly TextEdit[];
}

/** Plain studio box: everything the render cycle must not subscribe to. */
interface StudioBox {
  readonly blankAttempts: Map<string, number>;
  readonly dropped: Set<string>;
  readonly needRev: Map<string, number>;
  readonly stale: Set<string>;
  readonly hosts: Map<string, FrameHost>;
  hoverTimer: number;
  playHandle: number;
  readonly snapshots: SnapshotQueue;
  readonly snapping: Set<string>;
  visibleIds: string[];
  viewport: { x: number; y: number; width: number; height: number };
  zoomTimer: number;
  readonly cards: CardStore;
  actions: StudioActions | null;
  readonly project: {
    current: {
      assets: ReadonlyMap<string, string>;
      compiled: CompiledProject | null;
    };
  };
  undo: UndoEntry[];
  redo: UndoEntry[];
}

export const Studio = () => {
  const status = atom("");
  const report = (message: string): void => status.set(message);
  const studio = useStudio(report);

  const selectedId = atom<string | null>(null);
  const hoveredRaw = atom<string | null>(null);
  const dwell = atom<string | null>(null);
  const selection = atom<Selection | null>(null);
  const playTime = atom(0);
  const playing = atom(false);
  const zoom = atom(0.35);
  const pan = atom({ x: 80, y: 60 });
  const recent = atom<readonly string[]>([]);
  const editing = atom<ReadonlySet<string>>(new Set());

  const viewOnly = atom(
    window.matchMedia("(max-width: 700px), (pointer: coarse) and (max-width: 1100px)").matches,
  );

  const dark = atom(new URLSearchParams(window.location.search).get("theme") === "dark");

  /** Benchmark comparison: render every artboard, no virtualization. */
  const flat = new URLSearchParams(window.location.search).get("flat") === "1";

  const chrome = (): { background: string; text: string } =>
    dark()
      ? { background: "#1e293b", text: "#e2e8f0" }
      : { background: "#ffffff", text: "#0f172a" };

  // Plain values would be reborn on every render; this box lives on.
  const box = atom.lazy<StudioBox>(
    () => ({
      blankAttempts: new Map<string, number>(),
      dropped: new Set<string>(),
      /**
       * The revision each artboard must show. An edit sets it for every
       * board it touches; the pump reshoots anything older until the stored
       * picture carries exactly this revision, then the entry is dropped.
       * The map (not each call path) owns the duty, so no store, drop or
       * eviction can lose a pending update: the loop invariant re-takes any
       * picture older than its need.
       */
      needRev: new Map<string, number>(),
      stale: new Set<string>(),
      hosts: new Map<string, FrameHost>(),
      hoverTimer: 0,
      playHandle: 0,
      snapshots: new SnapshotQueue(),
      snapping: new Set<string>(),
      // SAFETY: the canvas starts with nothing visible; the empty array is exactly string[] by construction.
      visibleIds: [] as string[],
      viewport: { height: 0, width: 0, x: 0, y: 0 },
      zoomTimer: 0,
      /** One record of atoms per artboard: the cards' own state. */
      cards: createCardStore(),
      actions: null,
      project: {
        current: {
          assets: new Map<string, string>(),
          compiled: null,
        },
      },
      undo: [],
      redo: [],
    }),
    { snapshot: false },
  );

  const cards = (): CardStore => box().cards;
  const timeOf = (id: string): number => cards().values.get(id)?.time ?? 0;

  /** Ids whose card is live right now. */
  const liveSet = (): Set<string> => {
    const live = new Set<string>();

    for (const [id, value] of cards().values) {
      if (value.live) {
        live.add(id);
      }
    }

    return live;
  };

  /** Move the canvas so an artboard's top-left lands at a fixed point. */
  const panTo = (id: string): void => {
    const board = studio.state().manifest.artboards.find((entry) => entry.id === id);

    if (board) {
      const value = zoom();
      pan.set({ x: 220 - board.x * value, y: 150 - board.y * value });
    }
  };

  const center = (id: string): void => {
    panTo(id);
    select(id);
  };

  const wantedLive = (): Set<string> =>
    new Set(
      liveIds({
        budget: 2,
        editing: editing(),
        hovered: dwell(),
        recent: recent(),
        selected: selectedId(),
      }),
    );

  const syncLive = (): void => {
    const wanted = wantedLive();
    let changed = false;

    for (const [id, value] of cards().values) {
      const want = wanted.has(id);

      if (value.live !== want) {
        changed = true;
        writeCard(cards(), id, { live: want });
      }
    }

    if (changed) {
      pump();
    }
  };

  const reloadHost = (id: string): Promise<void> => {
    const host = box().hosts.get(id);
    const state = studio.state();
    const board = state.manifest.artboards.find((entry) => entry.id === id);

    if (!host || !board || !state.compiled) {
      return Promise.resolve();
    }

    const job = {
      artboard: board,
      assets: studio.assets(state.files),
      compiled: state.compiled,
      time: timeOf(id),
    };

    return (async () => {
      try {
        // A mount or an earlier reload may still be in flight; loads into
        // one frame must not overlap, so let it land first.
        await host.lastLoad;

        if (box().hosts.get(id) !== host) {
          return;
        }

        await host.load(job);
      } catch (error) {
        if (box().hosts.get(id) !== host) {
          return;
        }

        const message = error instanceof Error ? error.message : String(error);

        writeCard(cards(), id, { dead: message });
        report(message);
      }
    })();
  };

  const artboardsOf = (change: Change): string[] => {
    const files = new Set([
      ...change.edits.map((edit) => edit.file),
      ...Object.keys(change.create ?? {}),
      ...(change.remove ?? []),
    ]);

    const boards = studio.state().manifest.artboards;

    const shared = [...files].some((file) => !boards.some((board) => board.file === file));

    return boards.filter((board) => shared || files.has(board.file)).map((board) => board.id);
  };

  /** Affected artboards currently in view: only these stay live or pinned. */
  const nearIds = (ids: readonly string[]): string[] => {
    const seen = new Set(box().visibleIds);

    return ids.filter((id) => seen.has(id));
  };

  /** The inverse edits restoring the pre-change file contents, if simple. */
  const snapshotInverse = (change: Change): UndoEntry | null => {
    try {
      if (change.create || change.remove) {
        return null;
      }

      const { files } = studio.state();

      const edits = change.edits.map((edit) => {
        const content = files.get(edit.file);

        if (content === undefined || content instanceof Uint8Array) {
          throw new TypeError(`cannot undo a binary file ${edit.file}`);
        }

        return {
          end: edit.start + edit.insert.length,
          file: edit.file,
          insert: content.slice(edit.start, edit.end),
          start: edit.start,
        };
      });

      return { edits, label: change.author };
    } catch {
      return null;
    }
  };

  /**
   * Send a change, reload what it touched. Records the inverse for undo (or
   * redo, when this change is itself an undo). Never rejects.
   */
  const commitChange = async (
    change: Change,
    apply: (change: Change) => Promise<boolean>,
    pushTo: "undo" | "redo",
  ): Promise<boolean> => {
    const ids = nearIds(artboardsOf(change));
    const wasLive = liveSet();
    const inverse = snapshotInverse(change);
    editing.set(new Set([...editing(), ...ids]));
    const ok = await apply(change);

    if (ok) {
      recent.set([...ids, ...recent().filter((entry) => !ids.includes(entry))].slice(0, 10));

      if (pushTo === "undo") {
        if (inverse) {
          box().undo.push(inverse);
        }

        box().redo = [];
      } else if (inverse) {
        box().redo.push(inverse);
      }
    }

    editing.set(new Set());
    syncLive();

    if (ok) {
      await afterEdit(change, wasLive);
    }

    return ok;
  };

  /** Send an edit, reload what it touched. Never rejects. */
  const applyEdit = (change: Change): Promise<boolean> =>
    commitChange(change, (next) => studio.edit(next), "undo");

  const undo = (): Promise<boolean> => {
    const entry = box().undo.pop();

    if (!entry) {
      return Promise.resolve(false);
    }

    const change: Change = {
      author: "undo",
      base: studio.state().revision,
      edits: [...entry.edits],
      id: crypto.randomUUID(),
    };

    return commitChange(change, (next) => studio.edit(next), "redo");
  };

  const redo = (): Promise<boolean> => {
    const entry = box().redo.pop();

    if (!entry) {
      return Promise.resolve(false);
    }

    const change: Change = {
      author: "redo",
      base: studio.state().revision,
      edits: [...entry.edits],
      id: crypto.randomUUID(),
    };

    return commitChange(change, (next) => studio.edit(next), "undo");
  };

  /**
   * After a change lands: live frames that were already up reload in place
   * (fresh mounts boot straight into the new build, so only those reload),
   * and idle boards in view drop their bitmap so the next pump reshoots
   * them first. Boards far off-screen only lose their picture and stay
   * dropped until they come near again. Waits for the live reloads, so the
   * edit is on pixels before the board is released.
   */
  const afterEdit = async (change: Change, wasLive: ReadonlySet<string>): Promise<void> => {
    const jobs: Promise<void>[] = [];
    const seen = new Set(box().visibleIds);
    const { revision } = studio.state();
    const live = liveSet();

    for (const id of artboardsOf(change)) {
      const value = cards().values.get(id);

      // A faulted board gets a second chance with the new build: the edit
      // clears its error card, a stopped frame starts again, and the pump
      // reshoots it like any other.
      if (value?.dead || value?.retired) {
        writeCard(cards(), id, { dead: null, retired: false });
        box().snapshots.forget(id);
      }

      // The board must show this revision from here on: the pump reshoots
      // anything older until equal, and the entry clears when it lands.
      box().needRev.set(id, revision);

      if (live.has(id)) {
        if (wasLive.has(id)) {
          jobs.push(reloadHost(id));

          // The live frame shows the new build, but its idle bitmap is now
          // older: drop it so an eviction reshoots instead of showing stale
          // pixels. The board stays live, so nothing on screen flickers.
          writeCard(cards(), id, { shot: null });
        }
      } else {
        writeCard(cards(), id, { shot: null });

        if (seen.has(id)) {
          box().dropped.delete(id);
        } else {
          // Far off-screen: lose the picture and stay out of the picture
          // pool until the board is back in view, instead of
          // photographing the whole project behind every edit.
          box().stale.add(id);
        }
      }

      writeCard(cards(), id, { box: null });
    }

    pump();
    await Promise.all(jobs);
  };

  /** Boards past this gap shoot only when the main thread idles. */
  const IDLE_CELLS = 2;

  // The scale the pool should photograph a board at right now. Far boards
  // stay capped below full need until the viewport comes near: a bitmap is
  // uncompressed, so a far 2x picture is megabytes the card only shrinks
  // for display. One phase: without the encode stall every scale
  // photographs in milliseconds, so coverage needs no tiny preview.
  const targetScale = (gap: number): number => {
    const need = shotScale(zoom());

    if (gap > IDLE_CELLS * CELL) {
      return Math.min(need, 1);
    }

    return need;
  };

  /**
   * The board's viewport gap when it needs a picture now, else null. A
   * softer picture stays on screen until the sharper one is ready: the
   * board only reshoots when its bitmap is below the current step, or
   * older than the revision it must show (see needRev): anything older is
   * retaken until equal, so no path can leave stale pixels.
   */
  const gapIfDue = (
    board: Artboard,
    shot: { rev: number; scale: number } | null,
    needRev: number | undefined,
    inView: boolean,
  ): number | null => {
    const value = cards().values.get(board.id);

    if (value?.live || box().snapping.has(board.id) || value?.dead) {
      return null;
    }

    const gap = gapToViewport(board, box().viewport);

    // Compared with the scale this board would really be taken at: asking
    // for more than that would photograph it again forever.
    if (
      (shot?.scale ?? -1) >= targetScale(gap) &&
      (needRev === undefined || shot?.rev === needRev)
    ) {
      return null;
    }

    if (box().dropped.has(board.id) && gap > IDLE_CELLS * CELL) {
      return null;
    }

    if (box().stale.has(board.id) && !inView) {
      return null;
    }

    return gap;
  };

  /** Pick the unshot board nearest the viewport: visible first, then near,
   * then far when idle. Boards dropped as far-off-screen stay dropped until
   * the viewport comes near. Coverage always beats sharpening: an
   * unpictured board wins over a softer picture at any gap, so a slow
   * multi-megapixel upgrade can never starve a board with no picture while
   * the gate only needs any picture.
   */
  const pickNext = (state: StudioState): { board: Artboard; scale: number } | null => {
    let next: Artboard | null = null;
    let nextGap = Infinity;
    let nextSoft: Artboard | null = null;
    let nextSoftGap = Infinity;
    const inView = new Set(box().visibleIds);

    for (const board of state.manifest.artboards) {
      const shot = cards().values.get(board.id)?.shot ?? null;

      const gap = gapIfDue(board, shot, box().needRev.get(board.id), inView.has(board.id));

      if (gap === null) {
        continue;
      }

      if (shot === null) {
        if (gap < nextGap) {
          next = board;
          nextGap = gap;
        }
      } else if (gap < nextSoftGap) {
        nextSoft = board;
        nextSoftGap = gap;
      }
    }

    // Sharpening only runs when every board in reach already has a picture.
    const pick = next ?? nextSoft;

    if (!pick) {
      return null;
    }

    nextGap = pick === next ? nextGap : nextSoftGap;
    next = pick;

    return { board: next, scale: targetScale(nextGap) };
  };

  /** Fill every free picture frame, nearest-first. A pan only changes what
   * the next free frame picks up: in-flight shots finish in milliseconds,
   * stale scales drop out of the queue on pickup, and retries wait behind
   * the others, so panning never leaves the queue busy with boards nobody
   * looks at.
   */
  const pump = (): void => {
    const state = studio.state();

    if (!state.compiled) {
      return;
    }

    for (;;) {
      if (box().snapshots.spare() <= 0) {
        return;
      }

      const next = pickNext(state);

      if (!next) {
        return;
      }

      box().snapping.add(next.board.id);
      void shootOne(next.board, next.scale, state);
    }
  };

  // Every pool completion repumps the studio: a freed frame with an empty
  // pool queue means an unshot board is waiting outside, and only the
  // studio knows the priority order to send next.
  box().snapshots.onFree = pump;

  /** One picture through the pool, then the next free frame's pick. */
  const shootOne = async (board: Artboard, scale: number, state: StudioState): Promise<void> => {
    if (!state.compiled) {
      box().snapping.delete(board.id);

      return;
    }

    // No idle wait, even far off-screen: a shot costs milliseconds on the
    // editor thread (the frame photographs in its own process), and the
    // pump sends visible boards first, so far ones only fill free frames.
    // Waiting for idle moments here serialized far boards behind two-second
    // timeouts while the pool sat free. The canvas bench watches pan fps.
    if (studio.state().revision !== state.revision) {
      // An edit landed while this shoot waited its turn: shooting the old
      // build now only burns queue time (its bitmap is discarded below), so
      // skip it. The finally below repumps this board with the newer build.
      return;
    }

    try {
      const bitmap = await box().snapshots.shoot(
        {
          artboard: board,
          assets: studio.assets(state.files),
          compiled: state.compiled,
          time: timeOf(board.id),
        },
        scale,
      );

      if (isBlank(bitmap)) {
        // The capture raced the boot and came out transparent: refuse it
        // and retry at the pool's pace. The finally below repumps this
        // same board while it stays unshot.
        bitmap.close();
        const tried = (box().blankAttempts.get(board.id) ?? 0) + 1;
        box().blankAttempts.set(board.id, tried);

        if (tried > 5) {
          box().blankAttempts.delete(board.id);
          throw new ArtboardShotError(`shot for ${board.id} came out blank`);
        }

        const gate = Promise.withResolvers<undefined>();
        window.setTimeout(() => gate.resolve(undefined), 400);
        await gate.promise;

        return;
      }

      box().blankAttempts.delete(board.id);

      if (studio.state().revision !== state.revision) {
        // An edit landed while the pool worked through its queue: the
        // edit queued a fresh reshoot, so this stale picture must not
        // overwrite it. The finally below repumps with the newer build.
        bitmap.close();

        return;
      }

      if (scale >= (cards().values.get(board.id)?.shot?.scale ?? -1)) {
        writeCard(cards(), board.id, {
          shot: { canvas: pictureOf(bitmap), rev: state.revision, scale },
        });
        box().stale.delete(board.id);

        if (box().needRev.get(board.id) === state.revision) {
          // The duty is fulfilled: the picture carries the needed revision.
          box().needRev.delete(board.id);
        }
      } else {
        bitmap.close();
      }
    } catch (error) {
      // The pool retries picture-frame trouble by itself and only rejects
      // when the artboard is at fault (or the pool closed under us): the
      // fault gets its own error card with Reload, and everything else
      // goes on. A superseded shot is neither: its frame was recycled
      // under it, and the retry already repumps this board. Nothing about
      // the picture frame ever reaches the header.
      if (error instanceof ArtboardShotError) {
        writeCard(cards(), board.id, { dead: error.message });
      } else if (
        error instanceof Error &&
        error.message !== "picture pool closed" &&
        error.message !== "superseded" &&
        !box().snapshots.closed
      ) {
        report(error.message);
      }
    } finally {
      box().snapping.delete(board.id);
      pump();
    }
  };

  /** Revoke far off-screen pictures once they use real memory. */
  const DROP_CELLS = 6;
  const KEEP_MAX = 150;

  const dropFar = (): void => {
    const pictured = [...cards().values].filter(([, value]) => value.shot);

    if (pictured.length <= KEEP_MAX) {
      return;
    }

    const { viewport } = box();

    if (viewport.width === 0) {
      return;
    }

    const byId = new Map(studio.state().manifest.artboards.map((board) => [board.id, board]));

    const scored = pictured
      .flatMap(([id]) => {
        if (cards().values.get(id)?.live) {
          return [];
        }

        const gap = gapToViewport(byId.get(id) ?? { height: 0, width: 0, x: 0, y: 0 }, viewport);

        return gap > DROP_CELLS * CELL ? [{ gap, id }] : [];
      })
      .toSorted((a, b) => b.gap - a.gap);

    let count = pictured.length;

    for (const entry of scored) {
      if (count <= KEEP_MAX) {
        break;
      }

      writeCard(cards(), entry.id, { shot: null });
      box().dropped.add(entry.id);
      count -= 1;
    }
  };

  /** The canvas reports its visible set and world viewport when either changes. */
  const onVisible = (
    ids: readonly string[],
    viewport: { x: number; y: number; width: number; height: number },
  ): void => {
    box().viewport = viewport;
    box().visibleIds = [...ids];

    queueMicrotask(() => {
      for (const id of box().dropped) {
        const board = studio.state().manifest.artboards.find((entry) => entry.id === id);

        if (board && gapToViewport(board, box().viewport) <= IDLE_CELLS * CELL) {
          box().dropped.delete(id);
        }
      }

      dropFar();
      pump();
    });
  };

  const stopPlay = (): void => {
    playing.set(false);
    cancelAnimationFrame(box().playHandle);
  };

  const select = (id: string | null): void => {
    const prev = selectedId();

    if (prev !== id) {
      if (prev) {
        writeCard(cards(), prev, { selected: false });
      }

      if (id) {
        writeCard(cards(), id, { selected: true });
      }
    }

    stopPlay();
    selectedId.set(id);
    selection.set(null);

    if (id) {
      recent.set([id, ...recent().filter((entry) => entry !== id)].slice(0, 10));
      playTime.set(timeOf(id));
    }

    syncLive();
  };

  const pick = async (id: string, x: number, y: number): Promise<void> => {
    const host = box().hosts.get(id);

    if (!host || selectedId() !== id) {
      return;
    }

    try {
      const hit = await host.hitTest(x, y);

      const found = hit.mark ? splitMark(studio.state().outline, hit.mark) : null;

      if (!found || !hit.mark) {
        selection.set(null);

        return;
      }

      selection.set({ copy: hit.copy, file: found.file, index: found.index });

      const measured = await host.measure(hit.mark, hit.copy);

      if (measured) {
        writeCard(cards(), id, { box: measured });
      }
    } catch (error) {
      report(error instanceof Error ? error.message : String(error));
    }
  };

  const openText = async (id: string, x: number, y: number): Promise<void> => {
    const host = box().hosts.get(id);

    if (!host) {
      return;
    }

    try {
      const hit = await host.hitTest(x, y);

      if (!hit.mark) {
        return;
      }

      const found = splitMark(studio.state().outline, hit.mark);

      if (!found) {
        return;
      }

      const { files } = studio.state();

      const element = resolveSelection(studio.state().outline, {
        copy: hit.copy,
        file: found.file,
        index: found.index,
      });

      const text = element && findText(files, element.file, element.source.start);

      if (!text || text.locked !== undefined) {
        report(
          text
            ? `This text cannot be edited here: it ${text.locked}`
            : "This text cannot be edited here.",
        );

        return;
      }

      stopPlay();

      // The edit happens in editor DOM over the live frame: project code
      // never sees a keystroke. The frame's box positions the input; the
      // committed string lands as a normal edit and reloads the frame. The
      // draft carries its own locator, so the commit never depends on the
      // panel selection surviving the typing.
      const frameBox = await host.measure(hit.mark, hit.copy);

      if (!frameBox) {
        report("This text cannot be edited here.");

        return;
      }

      selection.set({ copy: hit.copy, file: found.file, index: found.index });
      status.set("");
      editing.set(new Set([...editing(), id]));
      writeCard(cards(), id, {
        text: {
          box: frameBox,
          copy: hit.copy,
          file: found.file,
          index: found.index,
          value: text.value,
        },
      });
      syncLive();
    } catch (error) {
      report(error instanceof Error ? error.message : String(error));
    }
  };

  /** Commit the overlay draft as a normal edit; cancel drops it. */
  const commitText = (id: string, value: string): void => {
    const draft: TextDraft | null = cards().values.get(id)?.text ?? null;
    writeCard(cards(), id, { text: null });

    if (draft) {
      editing.set(new Set([...editing()].filter((entry) => entry !== id)));
      editText(value, {
        copy: draft.copy,
        file: draft.file,
        index: draft.index,
      });
    }
  };

  const cancelText = (id: string): void => {
    writeCard(cards(), id, { text: null });
    editing.set(new Set([...editing()].filter((entry) => entry !== id)));
  };

  const editText = (value: string, at: Selection | null): void => {
    const state = studio.state();
    const element = resolveSelection(state.outline, at);

    if (!element) {
      return;
    }

    try {
      const text = findText(state.files, element.file, element.source.start);

      if (!text || text.locked !== undefined) {
        return;
      }

      const { file, source } = writeText(state.files, text, value);
      const edit = diffEdit(file, String(state.files.get(file)), source);

      if (edit) {
        const change: Change = {
          author: "editor",
          base: state.revision,
          edits: [edit],
          id: crypto.randomUUID(),
        };

        void applyEdit(change);
      }
    } catch (error) {
      report(error instanceof Error ? error.message : String(error));
    }
  };

  const editStyle = (styleId: string, property: string, value: string): void => {
    const picked = selection();
    const state = studio.state();

    if (!picked) {
      return;
    }

    try {
      const { file } = picked;

      const after = writeStyle(String(state.files.get(file)), styleId, property, value);

      const edit = diffEdit(file, String(state.files.get(file)), after);

      if (edit) {
        const change: Change = {
          author: "editor",
          base: state.revision,
          edits: [edit],
          id: crypto.randomUUID(),
        };

        void applyEdit(change);
      }
    } catch (error) {
      report(error instanceof Error ? error.message : String(error));
    }
  };

  const seekSelected = (ms: number): void => {
    const id = selectedId();

    const board = studio.state().manifest.artboards.find((entry) => entry.id === id);

    if (!id || !board?.duration) {
      return;
    }

    const clamped = Math.min(Math.max(ms, 0), board.duration);
    playTime.set(clamped);
    writeCard(cards(), id, { time: clamped });
    box().hosts.get(id)?.seek(clamped);
  };

  const togglePlay = (): void => {
    const id = selectedId();

    const board = studio.state().manifest.artboards.find((entry) => entry.id === id);

    if (!id || !board?.duration) {
      return;
    }

    if (playing()) {
      stopPlay();
      box().hosts.get(id)?.seek(playTime());

      return;
    }

    playing.set(true);
    let last = performance.now();

    const tick = (now: number): void => {
      if (!playing()) {
        return;
      }

      const ms = (playTime() + now - last) % (board.duration ?? 1);
      last = now;
      playTime.set(ms);
      box().hosts.get(id)?.seek(ms);
      box().playHandle = requestAnimationFrame(tick);
    };

    box().playHandle = requestAnimationFrame(tick);
  };

  const step = (frames: number): void => {
    const id = selectedId();

    const board = studio.state().manifest.artboards.find((entry) => entry.id === id);

    if (!id || !board?.duration) {
      return;
    }

    stopPlay();
    seekSelected(stepFrame(playTime(), frames, { duration: board.duration, frameRate: 30 }));
  };

  const onHover = (id: string | null): void => {
    const prev = hoveredRaw();
    hoveredRaw.set(id);

    if (prev !== id) {
      if (prev) {
        writeCard(cards(), prev, { hovered: false });
      }

      if (id) {
        writeCard(cards(), id, { hovered: true });
      }
    }

    window.clearTimeout(box().hoverTimer);

    if (id) {
      box().hoverTimer = window.setTimeout(() => {
        if (hoveredRaw() === id) {
          dwell.set(id);
          syncLive();
        }
      }, 250);
    } else {
      dwell.set(null);
      syncLive();
    }
  };

  const setZoom = (value: number): void => {
    zoom.set(value);
    window.clearTimeout(box().zoomTimer);
    box().zoomTimer = window.setTimeout(() => {
      // Sharpen idle bitmaps to the zoom they are actually seen at. Softer
      // pictures stay on screen until the sharper ones land, so zooming in
      // never blanks an artboard.
      const need = shotScale(zoom());

      if ([...cards().values].some(([, entry]) => (entry.shot?.scale ?? -1) < need)) {
        pump();
      }
    }, 600);
  };

  /** Drop one board's picture so the pump reshoots it: a test and bench probe. */
  const reshot = (id: string): void => {
    writeCard(cards(), id, { shot: null });
    pump();
  };

  const renderCounts = () => ({
    canvas: cards().canvasRenders,
    cards: [...cards().renders],
  });

  const resetRenderCounts = (): void => {
    cards().renders.clear();
    cards().canvasRenders = 0;
  };

  const onRetry = (id: string): void => {
    writeCard(cards(), id, { dead: null, retired: false });
    // A picture-pool failure retries from scratch; a live frame
    // reloads in place, and otherwise syncing may mount it live.
    box().snapshots.forget(id);
    const host = box().hosts.get(id);

    if (host) {
      host.retry();
    } else {
      syncLive();
    }

    pump();
  };

  const onHost = (id: string, host: FrameHost | null): void => {
    if (host) {
      box().hosts.set(id, host);
    } else {
      box().hosts.delete(id);
    }
  };

  const onDead = (id: string, message: string): void => {
    writeCard(cards(), id, { dead: message });
    report(message);
  };

  const onRetired = (id: string): void => {
    writeCard(cards(), id, { retired: true });
  };

  const seedOf: StudioActions["seedOf"] = (id) => {
    const value = cards().values.get(id);

    if (!value) {
      throw new Error(`no card record for ${id}`);
    }

    return value;
  };

  let { actions } = box();

  if (!actions) {
    const stable: StudioActions = {
      cancelText,
      commitText,
      host: onHost,
      hover: onHover,
      fail: onDead,
      mount: (id, handles) => {
        cards().mounted.set(id, handles);
      },
      move: (id, x, y) => studio.move(id, x, y),
      noteRender: (id) => {
        const seen = cards().renders.get(id) ?? 0;
        cards().renders.set(id, seen + 1);
      },
      openText,
      pick,
      redo,
      resize: (id, width, height) => studio.resize(id, width, height),
      retire: onRetired,
      retry: onRetry,
      seedOf,
      select,
      setPan: (x, y) => pan.set({ x, y }),
      setZoom,
      undo,
      unmount: (id) => {
        cards().mounted.delete(id);
      },
      viewport: (viewport) => {
        box().viewport = viewport;
      },
      visible: onVisible,
    };

    box().actions = stable;
    actions = stable;
  }

  watch.once(({ signal }) => {
    studio.start();
    select("landing");

    const media = window.matchMedia(
      "(max-width: 700px), (pointer: coarse) and (max-width: 1100px)",
    );

    const onMedia = (): void => viewOnly.set(media.matches);
    media.addEventListener("change", onMedia);

    // Pictures are shot for one pixel ratio: moving the window across
    // monitors with different ratios leaves them soft until something
    // repumps. The query re-arms itself, since a second hop may not flip
    // this same query again.
    let dpr = window.matchMedia(`(resolution: ${String(window.devicePixelRatio)}dppx)`);

    const onDpr = (): void => {
      dpr.removeEventListener("change", onDpr);
      dpr = window.matchMedia(`(resolution: ${String(window.devicePixelRatio)}dppx)`);
      dpr.addEventListener("change", onDpr);

      if ([...cards().values].some(([, entry]) => (entry.shot?.scale ?? -1) < shotScale(zoom()))) {
        pump();
      }
    };

    dpr.addEventListener("change", onDpr);

    // SAFETY: __studio is this proof's own test and bench handle, installed here and read from outside the bundle.
    (window as { __studio?: unknown }).__studio = {
      applyRemote: (change: Change): Promise<boolean> =>
        commitChange(change, (next) => studio.receive(next), "undo"),
      panTo,
      center,
      dead: (id: string) => cards().values.get(id)?.dead ?? null,
      hosts: box().hosts,
      move: (id: string, x: number, y: number) => studio.move(id, x, y),
      pick,
      revision: () => studio.state().revision,
      select,
      selected: () => ({ element: selection(), id: selectedId() }),
      visible: () => box().visibleIds,
      setZoom: (value: number) => setZoom(value),
      shots: () =>
        new Map(
          [...cards().values].flatMap(([id, value]) =>
            value.shot
              ? [
                  [
                    id,
                    {
                      canvas: value.shot.canvas,
                      rev: value.shot.rev,
                      scale: value.shot.scale,
                    },
                  ] as const,
                ]
              : [],
          ),
        ),
      state: () => studio.state(),
      undo,
      redo,
      reshot,
      unpicture: (id: string) => {
        writeCard(cards(), id, { shot: null });
      },
      quiescent: () => pickNext(studio.state()) === null,
      renderCounts,
      resetRenderCounts,
    };

    signal.addEventListener("abort", () => {
      media.removeEventListener("change", onMedia);
      dpr.removeEventListener("change", onDpr);
      stopPlay();
      box().snapshots.dispose();
      window.clearTimeout(box().hoverTimer);
      window.clearTimeout(box().zoomTimer);
    });
  });

  const state = studio.state();

  untrack(() => {
    let created = false;

    for (const board of state.manifest.artboards) {
      if (!cards().values.has(board.id)) {
        created = true;
      }

      syncCard(cards(), board);
    }

    if (cards().values.size !== state.manifest.artboards.length) {
      const ids = new Set(state.manifest.artboards.map((board) => board.id));

      for (const id of cards().values.keys()) {
        if (!ids.has(id)) {
          dropCard(cards(), id);
        }
      }
    }

    if (created) {
      // Writers ran before these records existed (boot selects before the
      // first records), so re-mirror the current sources onto newcomers.
      // Hovered is cosmetic and unpainted; live membership follows below.
      const selected = selectedId();

      for (const [id, value] of cards().values) {
        const wantSelected = id === selected;

        if (value.selected !== wantSelected) {
          writeCard(cards(), id, { selected: wantSelected });
        }
      }

      syncLive();
    }
  });

  box().project.current = {
    assets: studio.assets(state.files),
    compiled: state.compiled,
  };

  const selected = state.manifest.artboards.find((entry) => entry.id === selectedId()) ?? null;

  const picked = resolveSelection(state.outline, selection());
  const backed = viewOnly();

  return (
    <main
      {...stylex.attrs(styles.root)}
      data-studio=""
      style={{ backgroundColor: chrome().background, color: chrome().text }}
    >
      <header {...stylex.attrs(styles.header)}>
        <h1 {...stylex.attrs(styles.name)} style={{ color: chrome().text }}>
          Studio
        </h1>
        <button
          data-theme-toggle=""
          onclick={() => dark.set(!dark())}
          style={{
            backgroundColor: "transparent",
            border: "1px solid #94a3b8",
            borderRadius: 8,
            color: chrome().text,
            cursor: "pointer",
            fontSize: 13,
            padding: "6px 12px",
          }}
          type="button"
        >
          {dark() ? "Light" : "Dark"}
        </button>
        <button
          data-undo=""
          onclick={() => {
            void undo();
          }}
          style={{
            backgroundColor: "transparent",
            border: "1px solid #94a3b8",
            borderRadius: 8,
            color: chrome().text,
            cursor: "pointer",
            fontSize: 13,
            padding: "6px 12px",
          }}
          type="button"
        >
          Undo
        </button>
        <button
          data-redo=""
          onclick={() => {
            void redo();
          }}
          style={{
            backgroundColor: "transparent",
            border: "1px solid #94a3b8",
            borderRadius: 8,
            color: chrome().text,
            cursor: "pointer",
            fontSize: 13,
            padding: "6px 12px",
          }}
          type="button"
        >
          Redo
        </button>
        <span {...stylex.attrs(styles.status)} role="status">
          {status()}
        </span>
      </header>
      {backed ? (
        <p {...stylex.attrs(styles.notice)}>
          Editing needs a larger screen. Pan, zoom and play work here.
        </p>
      ) : null}
      <div {...stylex.attrs(styles.main)}>
        <div {...stylex.attrs(styles.column)} style={{ flexGrow: 1 }}>
          <InfiniteCanvas
            actions={actions}
            artboards={state.manifest.artboards}
            cards={cards()}
            dark={dark}
            flat={flat}
            pan={pan}
            pinned={editing()}
            project={box().project}
            selected={selectedId()}
            viewOnly={viewOnly}
            zoom={zoom}
          />
          {selected?.duration && !backed ? (
            <Transport
              composition={{
                duration: selected.duration,
                frameRate: 30,
                height: selected.height,
                name: selected.name,
                view: NullView,
                width: selected.width,
              }}
              onStep={step}
              onToggle={togglePlay}
              playing={playing()}
              status=""
              time={playTime}
            />
          ) : null}
        </div>
        {backed ? null : (
          <RightPanel
            dark={dark()}
            element={picked}
            files={state.files}
            onStyle={editStyle}
            onText={(value) => editText(value, selection())}
          />
        )}
      </div>
    </main>
  );
};
