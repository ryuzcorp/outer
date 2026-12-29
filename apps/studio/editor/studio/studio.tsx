/**
 * Outer Studio: an infinite canvas over one live `Y.Doc` per project.
 *
 * One browser tab shows every artboard; only the artboards in use run
 * live, the rest are bitmaps. Project code runs in sandboxed frames and
 * reaches the editor only through the typed protocol. The document is the
 * only state: local edits go through the client, remote updates arrive
 * through its events, and only the artboards that depend on a changed
 * file reload or reshoot. Pan, zoom, selection and open editors never
 * move for a remote update.
 */

import * as stylex from "@stylexjs/stylex";
import type { CompiledProject } from "areia/compiler";
import type {
  CanvasOp,
  PresenceView,
  Selection as LiveSelection,
  Shot,
  TextEdit,
} from "areia/live";
import { diffToEdits } from "areia/live";
import type { ProjectFiles } from "areia/project";
import { findText, mediaKind, writeText } from "areia/source";
import type { SourceElement } from "areia/source";
import { liveIds } from "areia/stage";
import type { Artboard } from "areia/stage";
import { button } from "coatx/button";
import { colors } from "coatx/tokens.stylex";
import { theme } from "coatx/themes.stylex";
import { tooltipContent } from "coatx/tooltip";
import { Tooltip, TooltipContent, TooltipTrigger } from "@ilha/ui-sdk/tooltip";
import { atom, untrack, watch } from "ilha";
import type { AtomHandle } from "ilha";
import { History, Moon, Redo2, Sun, Undo2 } from "lucide";

import { ExportButton } from "../export/export-dialog.tsx";
import { Icon } from "../icon.tsx";
import { Layers } from "../layers/layers.tsx";
import { isContainer } from "../layers/rows.ts";
import { elementAt } from "../selection.ts";
import type { Anchor, SelectedElement, Selection } from "../selection.ts";
import { usePlayback } from "../timeline/playback.ts";
import { showPreview } from "../timeline/preview.ts";
import { Timeline } from "../timeline/timeline.tsx";
import type { SourceChange } from "../timeline/timeline.tsx";
import { InfiniteCanvas } from "./canvas.tsx";
import type { CanvasShot, CardStore, StudioActions, TextDraft } from "./cards.ts";
import { createCardStore, syncCards, writeCard } from "./cards.ts";
import { createCommands } from "./commands.ts";
import type { Commands } from "./commands.ts";
import { createDirect, nodesOf, pickOf } from "./direct.ts";
import type { Direct, Pick } from "./direct.ts";
import type { FrameHost } from "./frames.ts";
import { swallowRejection } from "./frames.ts";
import { CELL } from "./grid.ts";
import { LostTextNotice } from "./lost-text.tsx";
import type { LostText } from "./lost-text.tsx";
import { locateLayer, mergeText, SourceModel } from "./model.ts";
import { RightPanel } from "./panel.tsx";
import { useScreen } from "./screen.ts";
import { ShortcutHelp, onShortcut, releaseTimeline } from "./shortcuts.tsx";
import { ArtboardShotError } from "./shot-error.ts";
import { StageChrome } from "./stage-chrome.tsx";
import { chooseFiles } from "./uploads.ts";
import { StageStatus } from "./upload-status.tsx";
import { SnapshotQueue } from "./snapshot-queue.ts";
import { useStudio } from "./store.ts";
import type { EntryAssets, FileStep } from "./store.ts";

/** Paste pictures from the computer onto the selected artboard. */
const pasteFiles = (
  event: ClipboardEvent,
  viewOnly: boolean,
  upload: (files: File[]) => void,
): void => {
  // A phone only pans, zooms and plays, and typing into text stays text.
  if (viewOnly) {
    return;
  }

  if (
    event.target instanceof HTMLElement &&
    event.target.closest("input, textarea, [contenteditable], [data-text-overlay]")
  ) {
    return;
  }

  const files = [...(event.clipboardData?.files ?? [])];

  if (files.length === 0) {
    return;
  }

  event.preventDefault();
  upload(files);
};

/** The document classes behind the dark theme. Referenced here so the
 * theme CSS ships with the editor bundle, whatever the shell bakes in. */
const darkClasses = theme("dark").split(" ");

/**
 * One source of truth for the theme: `?theme=` wins, then the toggle's
 * last stored choice, then the system setting.
 */
const initialDark = (): boolean => {
  const param = new URLSearchParams(window.location.search).get("theme");

  if (param === "dark") {
    return true;
  }

  if (param === "light") {
    return false;
  }

  try {
    const stored = window.localStorage.getItem("studio.theme");

    if (stored === "dark") {
      return true;
    }

    if (stored === "light") {
      return false;
    }
  } catch {
    // A private window forgets the choice: fall through to the system.
  }

  return window.matchMedia("(prefers-color-scheme: dark)").matches;
};

/**
 * Follow the theme atom on the document: the class paints coatx tokens,
 * color-scheme and the page background match it. The shell bakes in no
 * theme, so this (and the first-paint script ahead of it) is what does.
 * A `?theme=` visit previews without adopting: only the toggle stores.
 */
const followTheme = (dark: AtomHandle<boolean>): void => {
  watch(dark, () => {
    const root = document.documentElement;

    for (const name of darkClasses) {
      root.classList.toggle(name, dark());
    }

    root.style.colorScheme = dark() ? "dark" : "light";
    // A token var, not a hard-coded shade: the page behind the app flips
    // with the same theme class as the editor.
    root.style.backgroundColor = colors.background;
  });
};

/** Remember the toggle's choice: a `?theme=` visit never writes. */
const storeTheme = (value: boolean): void => {
  try {
    window.localStorage.setItem("studio.theme", value ? "dark" : "light");
  } catch {
    // A private window forgets the choice; the atom still holds it.
  }
};

/**
 * Mirror other people's presence onto the board labels: every entry paints
 * its board, and several guests on one board stay readable, joined into
 * the label. Runs in the tracked body, so arrivals repaint the labels on
 * their own instead of waiting for the next edit.
 */
const syncGuests = (presence: readonly PresenceView[], cards: CardStore): void => {
  const guests = new Map<string, string[]>();

  for (const entry of presence) {
    const at = entry.selection?.artboard;

    if (at === undefined) {
      continue;
    }

    const seen = guests.get(at) ?? [];

    if (!seen.includes(entry.author)) {
      seen.push(entry.author);
    }

    guests.set(at, seen);
  }

  for (const [id, value] of cards.values) {
    const names = guests.get(id);
    const want = names !== undefined && names.length > 0 ? names.join(", ") : null;

    if (value.presence !== want) {
      writeCard(cards, id, { presence: want });
    }
  }
};

/** The selected artboard's tree, and whether the selection holds others. */
const layerView = (
  model: SourceModel,
  files: ProjectFiles,
  board: Artboard | null,
  commands: () => Commands,
) => {
  const tree = board ? model.layersOf(files, board.file) : [];
  const own = board ? commands().ownElement() : null;
  const layer = own === null ? null : (locateLayer(tree, own)?.layer ?? null);

  const file = board?.file ?? "";
  const code = String(files.get(file) ?? "");

  return { code, file, layout: layer !== null && isContainer(layer, code), own, tree };
};

/** Static header button classes: one string each, shared by every render. */
const headerIconButton = button({ size: "iconSm", variant: "outline" });
const headerIconButtonDisabled = button({ disabled: true, size: "iconSm", variant: "outline" });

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
    flexShrink: 0,
    gap: 8,
    height: 46,
    paddingLeft: 12,
    paddingRight: 12,
  },
  main: { display: "flex", flexGrow: 1, minHeight: 0 },
  stage: { flexGrow: 1, minHeight: 0, position: "relative" },
  name: {
    color: colors.foreground,
    flexShrink: 0,
    fontSize: 15,
    fontWeight: 700,
    margin: 0,
  },
  notice: {
    backgroundColor: colors.muted,
    color: colors.mutedForeground,
    flexShrink: 0,
    fontSize: 13,
    margin: 0,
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
  status: {
    color: colors.warning,
    flexGrow: 1,
    fontSize: 13,
    minWidth: 0,
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
  },
});

/** A frame's `file:offset` mark, taken apart. */
const splitMark = (mark: string) => {
  const colon = mark.lastIndexOf(":");

  return { file: mark.slice(0, colon), start: Number(mark.slice(colon + 1)) };
};

/** Which files differ between two snapshots: what an undo step touched. */
const filesChanged = (before: ProjectFiles, after: ProjectFiles): string[] => {
  const out: string[] = [];

  for (const [path, content] of after) {
    if (!before.has(path) || String(before.get(path)) !== String(content)) {
      out.push(path);
    }
  }

  for (const path of before.keys()) {
    if (!after.has(path)) {
      out.push(path);
    }
  }

  return out;
};

/** True when the board's middle sits inside the visible canvas. */
const inViewport = (
  board: { x: number; y: number; width: number; height: number },
  viewport: { x: number; y: number; width: number; height: number },
): boolean => {
  if (viewport.width === 0) {
    return true;
  }

  const cx = board.x + board.width / 2;
  const cy = board.y + board.height / 2;

  return (
    cx >= viewport.x &&
    cx <= viewport.x + viewport.width &&
    cy >= viewport.y &&
    cy <= viewport.y + viewport.height
  );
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

/** How many past selections an undo can bring one back from. */
const REMEMBERED = 50;

/** Plain studio box: everything the render cycle must not subscribe to. */
interface StudioBox {
  /**
   * What the person last chose, so Delete takes the artboard only when that
   * was the artboard itself, never because a selection was lost.
   */
  chosen: "artboard" | "element" | null;
  /** Past element selections, oldest first. */
  readonly picked: { readonly board: string; readonly selection: Selection }[];
  /** One name per selection, steady while edits move it. */
  readonly identities: WeakMap<Anchor, string>;
  identityCount: number;
  readonly blankAttempts: Map<string, number>;
  readonly dropped: Set<string>;
  readonly needRev: Map<string, number>;
  readonly stale: Set<string>;
  readonly hosts: Map<string, FrameHost>;
  hoverTimer: number;
  readonly snapshots: SnapshotQueue;
  readonly snapping: Set<string>;
  visibleIds: string[];
  viewport: { x: number; y: number; width: number; height: number };
  zoomTimer: number;
  readonly cards: CardStore;
  actions: StudioActions | null;
  readonly model: SourceModel;
  commands: Commands | null;
  direct: Direct | null;
  /** Reloads still on their way, by artboard: the newest one's number. */
  readonly loads: Map<string, number>;
  /** Later clicks outrank the answers to earlier ones. */
  pickTurn: number;
  /** Open the text editor on the selection once it is on screen. */
  typing: boolean;
  /** Words in the panel's Text field that are not saved yet. */
  field: { readonly at: Selection; readonly base: string; readonly value: string } | null;
  epoch: number;
  shotWorker: Worker | null;
  shotQueue: Promise<void>;
  readonly dragSend: { last: number; timer: number; pending: (() => void) | null };
  readonly project: {
    current: {
      assetsFor: (entry: string) => EntryAssets;
      exportBlock: (entry: string) => string | null;
      exportBlockAll: () => string | null;
      compiled: CompiledProject | null;
    };
  };
}

export const Studio = () => {
  const lostText = atom<LostText | null>(null);

  const studio = useStudio(
    (files) => {
      checkDrafts();
      const ids = studio.touchedBy(files);

      if (ids.length > 0) {
        touchLive(ids);
        changed(ids, liveSet());
      } else {
        // Only the canvas changed: an artboard someone added or resized
        // needs its picture.
        pump();
      }
    },
    // Several can be left out before any is copied: keep them all.
    ({ reason, text }) => {
      const kept = lostText();
      lostText.set({ reason, text: kept === null ? text : `${kept.text}\n${text}` });
    },
  );

  const selectedId = atom<string | null>(null);
  /** Files from the computer hover over bare canvas, beside every artboard. */
  const draggingFiles = atom(false, { snapshot: false });
  const hoveredRaw = atom<string | null>(null);
  const dwell = atom<string | null>(null);
  const selection = atom<Selection | null>(null);
  const zoom = atom(0.35);
  const pan = atom({ x: 80, y: 60 });
  const recent = atom<readonly string[]>([]);
  const editing = atom<ReadonlySet<string>>(new Set());

  const screen = useScreen();
  const { viewOnly } = screen;

  const dark = atom(initialDark());

  followTheme(dark);

  /** Benchmark comparison: render every artboard, no virtualization. */
  const flat = new URLSearchParams(window.location.search).get("flat") === "1";

  const noteText = "Editing needs a larger screen. Pan, zoom and play work here.";

  // Plain values would be reborn on every render; this box lives on.
  const box = atom.lazy<StudioBox>(
    () => ({
      blankAttempts: new Map<string, number>(),
      chosen: null,
      identities: new WeakMap<Anchor, string>(),
      identityCount: 0,
      picked: [],
      dragSend: { last: 0, pending: null, timer: 0 },
      dropped: new Set<string>(),
      /**
       * The content generation each artboard must show. An edit sets it for
       * every board it touches; the pump reshoots anything older until the
       * stored picture carries exactly this generation, then the entry is
       * dropped. The map (not each call path) owns the duty, so no store,
       * drop or eviction can lose a pending update: the loop invariant
       * re-takes any picture older than its need.
       */
      needRev: new Map<string, number>(),
      stale: new Set<string>(),
      hosts: new Map<string, FrameHost>(),
      hoverTimer: 0,
      snapshots: new SnapshotQueue(),
      snapping: new Set<string>(),
      // SAFETY: the canvas starts with nothing visible; the empty array is exactly string[] by construction.
      visibleIds: [] as string[],
      viewport: { height: 0, width: 0, x: 0, y: 0 },
      zoomTimer: 0,
      /** One record of atoms per artboard: the cards' own state. */
      cards: createCardStore(),
      actions: null,
      model: new SourceModel(),
      commands: null,
      direct: null,
      loads: new Map<string, number>(),
      pickTurn: 0,
      typing: false,
      field: null,
      epoch: 0,
      shotWorker: null,
      shotQueue: Promise.resolve(),
      project: {
        current: {
          assetsFor: () => ({ assets: new Map(), complete: true, over: null }),
          compiled: null,
          exportBlock: () => null,
          exportBlockAll: () => null,
        },
      },
    }),
    { snapshot: false },
  );

  const cards = (): CardStore => box().cards;
  const timeOf = (id: string): number => cards().values.get(id)?.time ?? 0;

  const playback = usePlayback({
    host: (id) => box().hosts.get(id),
    setTime: (id, ms) => writeCard(cards(), id, { time: ms }),
    timeOf,
  });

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
    let changedLive = false;

    for (const [id, value] of cards().values) {
      const want = wanted.has(id);

      if (value.live !== want) {
        changedLive = true;
        writeCard(cards(), id, { live: want });
      }
    }

    if (changedLive) {
      pump();
    }
  };

  /**
   * An edit puts its boards back in the live budget, as if just used: an
   * outside edit wakes its board into a frame instead of queueing behind
   * the snapshots.
   */
  const touchLive = (ids: readonly string[]): void => {
    recent.set([...ids, ...recent().filter((entry) => !ids.includes(entry))].slice(0, 10));
    syncLive();
  };

  /** The element at `start`: a tag, or a component in an artboard's tree. */
  const sourceAt = (file: string, start: number): SourceElement | null => {
    const state = studio.state();
    const element = elementAt(state, file, start);

    if (element !== null || state.files.get(file) !== state.shown.get(file)) {
      return element;
    }

    const found = locateLayer(box().model.layersOf(state.files, file), start)?.layer;

    return found ? { start, styles: [...found.styles], tag: found.tag } : null;
  };

  /** The selection as the sources have it now; null once its element is gone. */
  const resolve = (at: Selection | null): SelectedElement | null => {
    if (at === null) {
      return null;
    }

    const start = studio.locate(at.at);
    const source = start === null ? null : sourceAt(at.at.file, start);

    return source === null ? null : { copy: at.copy, file: at.at.file, source };
  };

  /**
   * What the panel keys off: one name for the life of a selection. Offsets
   * shift under remote edits; the anchor they hang from does not.
   */
  const identityOf = (at: Selection | null): string => {
    if (at === null) {
      return "none";
    }

    const known = box().identities.get(at.at);

    if (known !== undefined) {
      return known;
    }

    box().identityCount += 1;
    const identity = `selection-${String(box().identityCount)}`;
    box().identities.set(at.at, identity);

    return identity;
  };

  const boardNow = (): Artboard | null =>
    studio.state().manifest.artboards.find((entry) => entry.id === selectedId()) ?? null;

  /**
   * The frame's mark for an open draft, wherever its element has moved. Null
   * when the element is gone, and the frame then hides nothing.
   */
  const markOfDraft = (at: Anchor): string | null => {
    const start = studio.locate(at);

    return start === null ? null : `${at.file}:${String(start)}`;
  };

  /** A build reached the artboard's frame: draw and edit what it shows. */
  const landed = (id: string): void => {
    if (id !== selectedId()) {
      return;
    }

    direct().landed();

    if (box().typing) {
      box().typing = false;
      editSelected();
    }
  };

  /**
   * Queue the newest build on a live frame: the host loop converges on it,
   * so callers never await another caller's load to start one. Failures
   * surface through the host's `onFailed` (dead card plus header note).
   */
  const reloadHost = (id: string): void => {
    const host = box().hosts.get(id);
    const state = studio.state();
    const board = state.manifest.artboards.find((entry) => entry.id === id);

    if (!host || !board || !state.compiled) {
      return;
    }

    // While its pictures load, or past what its frame holds, the board
    // keeps its last picture: the arrival reloads it once they are there.
    const framed = studio.assetsFor(board.file, state.shown);

    if (framed.over !== null || !framed.complete) {
      return;
    }

    const { assets } = framed;

    // An open editor stays open across the reload: the new build hides
    // the same element again, so the typed text never doubles.
    const draft = cards().values.get(id)?.text ?? null;
    const mark = draft ? markOfDraft(draft.shows) : null;
    const turn = (box().loads.get(id) ?? 0) + 1;
    box().loads.set(id, turn);

    // A newer load settles this one early, so only the newest one counts.
    const settle = (): boolean => {
      const last = box().loads.get(id) === turn;

      if (last) {
        box().loads.delete(id);
      }

      return last;
    };

    // Live cards hear failures through onFailed; the promise only lands here.
    host
      .want({
        artboard: board,
        assets,
        compiled: state.compiled,
        conceal: draft && mark !== null ? { copy: draft.copy, mark } : null,
        time: timeOf(id),
      })
      .then(
        () => {
          if (settle()) {
            landed(id);
          }
        },
        () => {
          settle();
        },
      );
  };

  /**
   * Content changed for `ids` (a local edit, an undo step, or a remote
   * arrival the store already holds): live frames that were already up
   * reload in place, and idle boards in view drop their bitmap so the next
   * pump reshoots them first. Boards far off-screen only lose their picture
   * and stay dropped until they come near. View, selection and open
   * editors are untouched throughout.
   */
  const changed = (ids: readonly string[], wasLive: ReadonlySet<string>): void => {
    box().epoch += 1;
    const { epoch } = box();
    const seen = new Set(box().visibleIds);
    const live = liveSet();

    for (const id of ids) {
      const value = cards().values.get(id);

      // A faulted board gets a second chance with the new build: the edit
      // clears its error card, a stopped frame starts again, and the pump
      // reshoots it like any other.
      if (value?.dead || value?.retired) {
        writeCard(cards(), id, { dead: null, retired: false });
        box().snapshots.forget(id);
      }

      // The board must show this generation from here on: the pump reshoots
      // anything older until equal, and the entry clears when it lands.
      box().needRev.set(id, epoch);

      if (live.has(id)) {
        if (wasLive.has(id)) {
          reloadHost(id);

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
   * older than the generation it must show (see needRev): anything older is
   * retaken until equal, so no path can leave stale pixels.
   */
  const gapIfDue = (
    board: Artboard,
    shot: CanvasShot | null,
    need: number | undefined,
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
      shot !== null &&
      shot.width === board.width &&
      shot.height === board.height &&
      shot.scale >= targetScale(gap) &&
      (need === undefined || shot.rev === need)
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
   * then far when idle. Coverage always beats sharpening: an unpictured
   * board wins over a softer picture at any gap, so a slow multi-megapixel
   * upgrade can never starve a board with no picture while the gate only
   * needs any picture.
   */
  const pickNext = (): { board: Artboard; scale: number } | null => {
    const state = studio.state();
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

      const next = pickNext();

      if (!next) {
        return;
      }

      box().snapping.add(next.board.id);
      void shootOne(next.board, next.scale, box().epoch);
    }
  };

  // Every pool completion repumps the studio: a freed frame with an empty
  // pool queue means an unshot board is waiting outside, and only the
  // studio knows the priority order to send next.
  box().snapshots.onFree = pump;

  /**
   * The board's frame assets, or null while this shoot must wait: its
   * pictures still load, it brings more than its frame holds, or an edit
   * landed while it waited its turn (shooting the old build now only burns
   * queue time; the repump below retries with the newer build).
   */
  const shootReady = (board: Artboard, epoch: number): ReadonlyMap<string, string> | null => {
    if (box().epoch !== epoch) {
      return null;
    }

    const framed = studio.assetsFor(board.file, studio.state().shown);

    return framed.over === null && framed.complete ? framed.assets : null;
  };

  /**
   * A transparent capture raced the boot: refuse it and retry at the
   * pool's pace, failing the artboard after five blanks in a row.
   */
  const refuseBlank = async (board: Artboard, bitmap: ImageBitmap): Promise<void> => {
    bitmap.close();
    const tried = (box().blankAttempts.get(board.id) ?? 0) + 1;
    box().blankAttempts.set(board.id, tried);

    if (tried > 5) {
      box().blankAttempts.delete(board.id);
      throw new ArtboardShotError("This artboard came out blank. Reload it to try again.");
    }

    const gate = Promise.withResolvers<undefined>();
    window.setTimeout(() => gate.resolve(undefined), 400);
    await gate.promise;
  };

  /** One picture through the pool, then the next free frame's pick. */
  const shootOne = async (board: Artboard, scale: number, epoch: number): Promise<void> => {
    const state = studio.state();
    const assets = shootReady(board, epoch);

    if (!state.compiled || assets === null) {
      // The arrival reshoots once the pictures are there.
      box().snapping.delete(board.id);

      return;
    }

    // No idle wait, even far off-screen: a shot costs milliseconds on the
    // editor thread (the frame photographs in its own process), and the
    // pump sends visible boards first, so far ones only fill free frames.
    try {
      const bitmap = await box().snapshots.shoot(
        {
          artboard: board,
          assets,
          compiled: state.compiled,
          // Pool frames photograph: they never host an editor.
          conceal: null,
          time: timeOf(board.id),
        },
        scale,
      );

      if (isBlank(bitmap)) {
        // The finally below repumps this same board while it stays unshot.
        await refuseBlank(board, bitmap);

        return;
      }

      box().blankAttempts.delete(board.id);

      if (box().epoch !== epoch) {
        // An edit landed while the pool worked through its queue: the
        // edit queued a fresh reshoot, so this stale picture must not
        // overwrite it. The finally below repumps with the newer build.
        bitmap.close();

        return;
      }

      if (scale >= (cards().values.get(board.id)?.shot?.scale ?? -1)) {
        writeCard(cards(), board.id, {
          shot: {
            canvas: pictureOf(bitmap),
            height: board.height,
            rev: epoch,
            scale,
            width: board.width,
          },
        });
        box().stale.delete(board.id);

        // The picture carries its generation: every need up to it is
        // fulfilled. Exact equality stalls when a newer shot lands for an
        // older need, and the board never reshoots.
        if ((box().needRev.get(board.id) ?? Infinity) <= epoch) {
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
        writeCard(cards(), board.id, {
          dead: "This artboard could not be pictured. Reload it to try again.",
        });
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

  const sendPresence = (id: string | null): void => {
    if (id === null) {
      studio.select(null);

      return;
    }

    const element = resolve(selection());

    const next: LiveSelection =
      element === null
        ? { artboard: id }
        : { artboard: id, element: { file: element.file, offset: element.source.start } };

    studio.select(next);
  };

  const select = (id: string | null): void => {
    // Leaving a board commits its open editor, exactly like its blur
    // would: the typed text lands as a normal edit instead of stranding a
    // hidden element behind.
    for (const [other, value] of cards().values) {
      if (other !== id && value.text) {
        commitText(other, value.text.value);
      }
    }

    const prev = selectedId();

    if (prev !== id) {
      if (prev) {
        writeCard(cards(), prev, { selected: false });
      }

      if (id) {
        writeCard(cards(), id, { selected: true });
      }
    }

    playback.pause();
    box().direct?.hover(null);
    setSelection(null);
    box().chosen = null;
    selectedId.set(id);
    box().pickTurn += 1;

    if (id) {
      recent.set([id, ...recent().filter((entry) => entry !== id)].slice(0, 10));
      playback.time.set(timeOf(id));
    }

    sendPresence(id);
    syncLive();
  };

  /** The person chose an artboard itself: Delete may take it now. */
  const choose = (id: string | null): void => {
    select(id);
    box().chosen = "artboard";
  };

  /** Let go of the elements and choose the selected artboard itself. */
  const chooseBoard = (): void => {
    setSelection(null);
    box().chosen = "artboard";
    sendPresence(selectedId());
  };

  /** Change the element selection of the selected artboard. */
  const setSelection = (next: Selection | null): void => {
    const before = resolve(selection());
    selection.set(next);
    box().typing = false;
    const id = selectedId();
    const after = resolve(next);

    if (next !== null && id !== null) {
      box().chosen = "element";

      if (box().picked.push({ board: id, selection: next }) > REMEMBERED) {
        box().picked.shift();
      }
    }

    const moved =
      before?.file !== after?.file ||
      before?.source.start !== after?.source.start ||
      before?.copy !== after?.copy;

    // The outline of another element must not stand for this one until the
    // frame has measured it: a press inside it would drag the wrong thing.
    if (id !== null && (after === null || moved)) {
      writeCard(cards(), id, { box: null });
    }
  };

  /** Select the element now at `start` in `file`, or nothing. */
  const selectElement = (file: string, start: number | null, copy = 0): void => {
    const id = selectedId();

    if (id === null) {
      return;
    }

    const at = start === null ? null : studio.anchor(file, start);
    setSelection(at === null ? null : { at, copy });

    // Removing something is not choosing the artboard.
    if (at === null && box().chosen === "artboard") {
      box().chosen = null;
    }

    sendPresence(id);
    direct().outline();
  };

  const pick = async (id: string, x: number, y: number): Promise<void> => {
    const host = box().hosts.get(id);

    if (!host || selectedId() !== id) {
      return;
    }

    box().pickTurn += 1;
    const turn = box().pickTurn;

    try {
      const hit = await host.hitTest(x, y);
      const board = boardNow();

      if (turn !== box().pickTurn || !board) {
        return;
      }

      const target = hit.mark
        ? pickOf(box().model.drawnBy(studio.state().shown, board.file), board.file, {
            ...splitMark(hit.mark),
            copy: hit.copy,
          })
        : null;

      // Empty space is the artboard's own.
      if (!hit.mark) {
        chooseBoard();

        return;
      }

      // An element the sources no longer have chooses nothing.
      if (!target || sourceAt(target.file, target.start) === null) {
        setSelection(null);
        box().chosen = null;
        sendPresence(id);

        return;
      }

      selectElement(target.file, target.start, target.copy);
    } catch {
      // A failed pick leaves the selection alone: the frame will answer
      // the next one, and nothing about a missed click reaches the header.
    }
  };

  const openText = async (id: string, x: number, y: number): Promise<void> => {
    const host = box().hosts.get(id);

    if (!host) {
      return;
    }

    box().pickTurn += 1;

    try {
      const hit = await host.hitTest(x, y);
      const board = boardNow();

      if (!hit.mark || !board) {
        return;
      }

      // Double-click goes inside a component; text it takes from a prop is
      // edited on the instance instead.
      const deep = { ...splitMark(hit.mark), copy: hit.copy };
      const drawn = box().model.drawnBy(studio.state().shown, board.file);

      if (!(await openDraft(id, deep))) {
        await openDraft(id, pickOf(drawn, board.file, deep));
      }
    } catch {
      // A failed open leaves no draft: the next double-click retries, and
      // nothing about it reaches the header.
    }
  };

  /**
   * Edit an element's text in editor DOM over the live frame: project code
   * never sees a keystroke. The frame's box positions the input; the
   * committed string lands as a normal edit and reloads the frame. False
   * when the element has no text that can be edited here.
   */
  const openDraft = async (id: string, at: Pick): Promise<boolean> => {
    const host = box().hosts.get(id);
    const board = boardNow();

    if (!host || board?.id !== id || sourceAt(at.file, at.start) === null) {
      return false;
    }

    const { files, shown } = studio.state();
    const text = findText(files, at.file, at.start);

    const [node] = nodesOf(box().model.drawnBy(shown, board.file), board.file, at);

    if (!text || text.locked !== undefined || !node) {
      return false;
    }

    const measured = await host.measure(node.mark, node.copy);

    if (!measured.box) {
      return false;
    }

    // The frame hides its own copy first: the overlay paints the only
    // visible text from here on, at exactly the measured place. A frame
    // that never answers leaves no draft and no hiding behind.
    await host.conceal(node.mark, node.copy);

    const element = studio.anchor(at.file, at.start);
    const shows = splitMark(node.mark);
    const shownAt = studio.anchor(shows.file, shows.start);

    if (!element || !shownAt) {
      host.reveal();

      return false;
    }

    playback.pause();
    setSelection({ at: element, copy: at.copy });
    sendPresence(id);
    studio.note("");
    editing.set(new Set([...editing(), id]));
    writeCard(cards(), id, {
      box: measured.box,
      text: {
        at: element,
        box: measured.box,
        copy: node.copy,
        shows: shownAt,
        style: measured.style,
        base: text.value.replaceAll(/\r\n?/gu, "\n"),
        value: text.value,
      },
    });
    syncLive();

    return true;
  };

  /** True while the element an open text draft edits still exists in the project. */
  const draftAlive = (id: string, draft: TextDraft): boolean => {
    const state = studio.state();

    if (!state.manifest.artboards.some((entry) => entry.id === id)) {
      return false;
    }

    const atStart = studio.locate(draft.at);
    const showStart = studio.locate(draft.shows);

    if (atStart === null || showStart === null) {
      return false;
    }

    // While the file compiles cleanly, the anchored element itself must still be there.
    if (
      state.files.get(draft.at.file) === state.shown.get(draft.at.file) &&
      sourceAt(draft.at.file, atStart) === null
    ) {
      return false;
    }

    return true;
  };

  /** Close a draft whose element was deleted, keeping any typed words to copy. */
  const dropLostDraft = (id: string, draft: TextDraft, value = draft.value): void => {
    writeCard(cards(), id, { box: null, text: null });
    editing.set(new Set([...editing()].filter((entry) => entry !== id)));
    box().hosts.get(id)?.reveal();

    if (selectedId() === id) {
      setSelection(null);
      box().chosen = null;
      sendPresence(id);
    }

    loseText(value, draft.base);
  };

  /** Say that the element being typed into is gone, and keep any new words. */
  const loseText = (value: string, base: string): void => {
    if (value !== "" && value !== base) {
      lostText.set({ reason: "That element was deleted while you were typing.", text: value });
    } else {
      studio.note("That element was deleted.");
    }
  };

  /** Close any open text editor whose element disappeared in an outside edit. */
  const checkDrafts = (): void => {
    for (const [id, value] of cards().values) {
      if (value.text && !draftAlive(id, value.text)) {
        dropLostDraft(id, value.text);
      }
    }

    const { field } = box();

    if (field && resolve(field.at) === null) {
      box().field = null;
      loseText(field.value, field.base);
    }
  };

  /** Open the text editor on the selection, when it has text of its own. */
  const editSelected = (): void => {
    const id = selectedId();
    const element = resolve(selection());

    if (id !== null && element) {
      openDraft(id, { copy: element.copy, file: element.file, start: element.source.start }).catch(
        swallowRejection,
      );
    }
  };

  /** The draft's live text, synced on every keystroke. */
  const editDraft = (id: string, value: string): void => {
    const draft: TextDraft | null = cards().values.get(id)?.text ?? null;

    if (draft && draft.value !== value) {
      writeCard(cards(), id, { text: { ...draft, value } });
    }
  };

  /** Commit the overlay draft as a normal edit; cancel drops it. */
  const commitText = (id: string, value: string): void => {
    const draft: TextDraft | null = cards().values.get(id)?.text ?? null;

    if (!draft) {
      return;
    }

    if (!draftAlive(id, draft)) {
      dropLostDraft(id, draft, value);

      return;
    }

    writeCard(cards(), id, { text: null });
    editing.set(new Set([...editing()].filter((entry) => entry !== id)));
    // The reveal runs before the commit's own load: the fresh build
    // carries no concealment, so the text shows again either way.
    box().hosts.get(id)?.reveal();

    editText(value, draft.base, { at: draft.at, copy: draft.copy });
  };

  const cancelText = (id: string): void => {
    writeCard(cards(), id, { text: null });
    editing.set(new Set([...editing()].filter((entry) => entry !== id)));
    box().hosts.get(id)?.reveal();
  };

  /**
   * Save what the person typed over `base`, keeping what someone else changed
   * elsewhere in the same text meanwhile, as one step to undo. Words that
   * cannot be saved are offered to copy instead.
   */
  const editText = (value: string, base: string, at: Selection | null): void => {
    const state = studio.state();
    const element = resolve(at);

    if (value === base) {
      return;
    }

    if (!element) {
      lostText.set({
        reason:
          "That element is gone or its file has an error, so your text was not saved. Copy it to keep it.",
        text: value,
      });

      return;
    }

    try {
      const text = findText(state.files, element.file, element.source.start);

      if (!text || text.locked !== undefined) {
        lostText.set({
          reason: "That element changed, so your text was not saved. Copy it to keep it.",
          text: value,
        });

        return;
      }

      const current = text.value.replaceAll(/\r\n?/gu, "\n");
      const next = mergeText(base, value, current);

      if (next === current) {
        return;
      }

      const tag = studio.tag();

      const { file, source } = writeText(
        state.files,
        text,
        next,
        tag === undefined ? undefined : { tag },
      );

      studio.beginDrag();
      applyText(diffToEdits(file, String(state.files.get(file)), source), value);
    } catch (error) {
      lostText.set({
        reason: error instanceof Error ? error.message : String(error),
        text: value,
      });
    }
  };

  /** Follow one character of a file through everyone's edits. */
  const hold = (file: string, start: number): (() => number | null) => {
    const anchor = studio.anchor(file, start);

    return () => anchor && studio.locate(anchor);
  };

  /** A timeline change to the current source, as an undo step of its own. */
  const writeSource = ({ file, write }: SourceChange): string | null => {
    const before = String(studio.state().files.get(file));

    try {
      const edits = diffToEdits(file, before, write(before));
      studio.beginDrag();
      applyText(edits);
      studio.beginDrag();

      return null;
    } catch (error) {
      return error instanceof Error ? error.message : String(error);
    }
  };

  /** The selected board's frame with a change applied, or as the document has it. */
  const previewSource = (change: SourceChange | null): void => {
    const id = selectedId();
    const state = studio.state();
    const board = state.manifest.artboards.find((entry) => entry.id === id);
    const host = board && box().hosts.get(board.id);

    if (!board || !host) {
      return;
    }

    if (!change) {
      reloadHost(board.id);

      return;
    }

    try {
      const before = String(state.files.get(change.file));
      const files = new Map(state.shown).set(change.file, change.write(before));
      const framed = studio.assetsFor(board.file, files);

      if (framed.over !== null || !framed.complete) {
        return;
      }

      showPreview(host, {
        artboard: board,
        assets: framed.assets,
        entries: state.manifest.artboards.map((entry) => entry.file),
        files,
        time: timeOf(board.id),
      });
    } catch {
      // A change that does not build has no preview; the release says why.
    }
  };

  const setDuration = (duration: number): void => {
    const id = selectedId();

    if (id) {
      studio.beginDrag();
      studio.canvas([{ duration, id, op: "set" }]);
      studio.beginDrag();
    }
  };

  /** Reload and reshoot the artboards that read one of `files`. */
  const reload = (files: readonly string[]): void => {
    const ids = studio.touchedBy(files);

    touchLive(ids);
    void changed(ids, liveSet());
  };

  /** New files, edits and unused files in one step, shown at once. */
  const applyStep = (step: FileStep): string | null => {
    const problem = studio.applyFileStep(step);

    if (problem === null) {
      reload(step.edits.map((edit) => edit.file));
    }

    return problem;
  };

  /** Send text edits through the document and reshoot what they touched. */
  const applyText = (edits: readonly TextEdit[], typed?: string): void => {
    if (edits.length === 0) {
      return;
    }

    const ids = studio.touchedBy(edits.map((edit) => edit.file));

    studio.text(edits, typed);
    touchLive(ids);
    void changed(ids, liveSet());
  };

  /** Select again the latest past selection of this artboard still there. */
  const bringBack = (): void => {
    const id = selectedId();

    const last = box().picked.findLast(
      (entry) => entry.board === id && resolve(entry.selection) !== null,
    );

    if (last) {
      setSelection(last.selection);
      sendPresence(id);
      direct().outline();
    }
  };

  const undo = (): boolean => {
    const before = studio.state().files;
    const held = selection();

    // Only what the person's own step takes away comes back, never what
    // someone else removed.
    const mine = box().chosen === "element" && (held === null || resolve(held) !== null);

    if (!studio.undo()) {
      return false;
    }

    checkDrafts();

    if (mine && resolve(selection()) === null) {
      bringBack();
    }

    reload(filesChanged(before, studio.state().files));

    return true;
  };

  const redo = (): boolean => {
    const before = studio.state().files;

    if (!studio.redo()) {
      return false;
    }

    checkDrafts();
    reload(filesChanged(before, studio.state().files));

    return true;
  };

  const undoAgent = (): boolean => {
    const before = studio.state().files;

    if (!studio.undoAgent()) {
      return false;
    }

    checkDrafts();
    reload(filesChanged(before, studio.state().files));

    return true;
  };

  /** Drags send at most ~20 canvas ops a second; one drag stays one undo
   * step through the client's capture window. */
  const flushDrag = (): void => {
    const send = box().dragSend;
    window.clearTimeout(send.timer);

    if (send.pending) {
      send.last = performance.now();
      const run = send.pending;
      send.pending = null;
      run();
    }
  };

  const throttledCanvas = (op: CanvasOp): void => {
    const send = box().dragSend;
    const now = performance.now();

    if (now - send.last >= 50) {
      window.clearTimeout(send.timer);
      send.pending = null;
      send.last = now;
      studio.canvas([op]);

      return;
    }

    send.pending = () => {
      studio.canvas([op]);
    };

    window.clearTimeout(send.timer);
    send.timer = window.setTimeout(
      () => {
        send.last = performance.now();
        const run = send.pending;
        send.pending = null;
        run?.();
      },
      50 - (now - send.last),
    );
  };

  const beginDrag = (): void => {
    window.clearTimeout(box().dragSend.timer);
    box().dragSend.pending = null;
    studio.beginDrag();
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
      // A frame's first build comes from its own card.
      host.subscribe((message) => {
        if (message.kind === "painted" && !box().loads.has(id)) {
          landed(id);
        }

        // A build that lands after a seek or Play missed it.
        if (message.kind === "loaded") {
          playback.loaded(id);
        }
      });
    } else {
      box().hosts.delete(id);
      box().loads.delete(id);
    }
  };

  const commands = (): Commands => {
    const state = box();
    state.commands ??= createCommands({
      apply: applyText,
      applyStep,
      board: boardNow,
      boardChosen: () => box().chosen === "artboard",
      chooseBoard,
      element: () => resolve(selection()),
      model: state.model,
      reveal: panTo,
      select: (file, start) => selectElement(file, start),
      selectBoard: select,
      studio,
      typeInto: () => {
        box().typing = true;
      },
    });

    return state.commands;
  };

  const direct = (): Direct => {
    const state = box();
    state.direct ??= createDirect({
      board: boardNow,
      hold,
      busy: (id) => box().loads.has(id),
      cards,
      commands,
      element: () => resolve(selection()),
      host: (id) => box().hosts.get(id),
      model: state.model,
      studio,
    });

    return state.direct;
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
      beginDrag,
      cancelText,
      commitText,
      editDraft,
      endDrag: flushDrag,
      host: onHost,
      hover: onHover,
      dropFiles: (id, files) => commands().uploadTo(id, files),
      fail: (id, message) => {
        writeCard(cards(), id, { dead: message });
        studio.note(message);
      },
      grabElement: (id, event, surface) => direct().grabElement(id, event, surface),
      grabHandle: (id, edge, event, surface) => direct().grabHandle(id, edge, event, surface),
      mount: (id, handles) => {
        cards().mounted.set(id, handles);
      },
      move: (id, x, y) => throttledCanvas({ id, op: "move", x, y }),
      noteRender: (id) => {
        const seen = cards().renders.get(id) ?? 0;
        cards().renders.set(id, seen + 1);
      },
      openText,
      pick,
      redo,
      resize: (id, width, height) => throttledCanvas({ height, id, op: "resize", width }),
      retire: onRetired,
      retry: onRetry,
      seedOf,
      select: choose,
      setPan: (x, y) => pan.set({ x, y }),
      setZoom,
      undo,
      undoAgent,
      unmount: (id) => {
        // A board going away drops its editor with it: reveal first, so no
        // hidden element outlives the draft that owned it.
        const draft = cards().values.get(id)?.text ?? null;

        if (draft) {
          commitText(id, draft.value);
        }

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

  /**
   * The canvas as MCP sees it: every pool bitmap at its board's place,
   * composed and encoded off the main thread. One picture per request,
   * through one worker, so concurrent calls share the encode.
   */
  /** An agent waits this long for pictures that are not there yet. */
  const SHOT_WAIT_MS = 8000;

  /**
   * One artboard as it is now, for an agent: the card's picture when that
   * is current, else a new one. The selected artboard is a live frame and
   * has none, and one changed out of view waits for its picture until
   * someone looks at it.
   */
  const pictureNow = async (
    board: Artboard,
    scale: number,
    deadline: AbortSignal,
    tries = 2,
  ): Promise<CanvasImageSource | null> => {
    const value = cards().values.get(board.id);
    const need = box().needRev.get(board.id);
    const shot = value?.shot;

    if (
      shot &&
      shot.width === board.width &&
      shot.height === board.height &&
      (need === undefined || shot.rev === need)
    ) {
      return shot.canvas;
    }

    const state = studio.state();

    // A hidden tab photographs nothing until someone looks at it again.
    if (document.hidden || deadline.aborted || !state.compiled) {
      return null;
    }

    // Its pictures still load, or it brings more than its frame holds.
    const framed = studio.assetsFor(board.file, state.shown);

    if (framed.over !== null || !framed.complete) {
      return null;
    }

    const late = Promise.withResolvers<null>();
    deadline.addEventListener("abort", () => late.resolve(null), { once: true });

    const taken = box().snapshots.shoot(
      {
        artboard: board,
        assets: framed.assets,
        compiled: state.compiled,
        conceal: null,
        time: timeOf(board.id),
      },
      scale,
    );

    try {
      const bitmap = await Promise.race([taken, late.promise]);

      if (bitmap === null) {
        void taken.then(
          (unused) => unused.close(),
          () => null,
        );

        return null;
      }

      // Blank once is a capture that raced the boot; twice, it is empty.
      if (isBlank(bitmap) && tries > 1) {
        bitmap.close();

        return await pictureNow(board, scale, deadline, tries - 1);
      }

      return bitmap;
    } catch {
      return null;
    }
  };

  const shotCanvas = (maxBytes: number): Promise<Shot> => {
    const run = box().shotQueue.then(async () => {
      const boards = studio.state().manifest.artboards;

      if (boards.length === 0) {
        throw new Error("no artboards yet");
      }

      let left = Infinity;
      let top = Infinity;
      let right = -Infinity;
      let bottom = -Infinity;

      for (const board of boards) {
        left = Math.min(left, board.x);
        top = Math.min(top, board.y);
        right = Math.max(right, board.x + board.width);
        bottom = Math.max(bottom, board.y + board.height);
      }

      // One PNG must stay within the room's bounds: cap the long side.
      const scale = Math.min(1, 2048 / Math.max(1, right - left, bottom - top));
      const width = Math.max(1, Math.round((right - left) * scale));
      const height = Math.max(1, Math.round((bottom - top) * scale));

      const canvas = new OffscreenCanvas(width, height);
      const context = canvas.getContext("2d");

      if (!context) {
        throw new Error("no 2d context");
      }

      // The room behind the composed shot: the token light/dark paper,
      // resolved here because a 2d context takes no var().
      context.fillStyle = dark() ? "#09090b" : "#ffffff";
      context.fillRect(0, 0, width, height);

      context.imageSmoothingQuality = "high";

      const deadline = AbortSignal.timeout(SHOT_WAIT_MS);

      const pictures = await Promise.all(boards.map((board) => pictureNow(board, scale, deadline)));

      const missing: string[] = [];

      for (const [index, board] of boards.entries()) {
        const now = pictures[index] ?? null;
        const picture = now ?? cards().values.get(board.id)?.shot?.canvas;

        if (now === null) {
          missing.push(board.id);
        }

        if (picture) {
          context.drawImage(
            picture,
            (board.x - left) * scale,
            (board.y - top) * scale,
            board.width * scale,
            board.height * scale,
          );
        }

        if (picture instanceof ImageBitmap) {
          picture.close();
        }
      }

      let worker = box().shotWorker;

      if (!worker) {
        worker = new Worker(new URL("shot-worker.ts", import.meta.url), {
          type: "module",
        });
        box().shotWorker = worker;
      }

      const answer = Promise.withResolvers<string>();

      const onMessage = (event: MessageEvent<{ bytes?: ArrayBuffer }>): void => {
        if (!(event.data.bytes instanceof ArrayBuffer)) {
          answer.reject(new Error("the shot worker answered without pixels"));

          return;
        }

        const bytes = new Uint8Array(event.data.bytes);
        let binary = "";

        for (let i = 0; i < bytes.length; i += 0x80_00) {
          binary += String.fromCodePoint(...bytes.subarray(i, i + 0x80_00));
        }

        answer.resolve(`data:image/png;base64,${btoa(binary)}`);
      };

      const onError = (): void => {
        answer.reject(new Error("the shot worker failed"));
      };

      worker.addEventListener("message", onMessage, { once: true });
      worker.addEventListener("error", onError, { once: true });
      // A canvas that was drawn on cannot be handed over, its picture can.
      const picture = canvas.transferToImageBitmap();
      worker.postMessage({ maxBytes, picture }, [picture]);

      return { missing, png: await answer.promise };
    });

    // Requests share one encode at a time; a failure clears the way for
    // the next one instead of wedging the queue behind a rejection.
    box().shotQueue = run.then(
      (shot) => {
        void shot;
      },
      (error) => {
        void error;
      },
    );

    return run;
  };

  watch.once(({ signal }) => {
    const path = window.location.pathname;

    // `/sample` is the local canvas; `/p/<id>` its live room. `/` is the
    // project list and never mounts the editor.
    const project = path.startsWith("/p/")
      ? (/^\/p\/(?<id>[a-z0-9]{16})\/?$/u.exec(path)?.groups?.["id"] ?? null)
      : null;

    studio.start(project);
    studio.provideShots(shotCanvas);

    window.addEventListener(
      "keydown",
      (event: KeyboardEvent) => {
        // A phone only pans, zooms and plays.
        if (!viewOnly()) {
          onShortcut(event, {
            copy: () => commands().copy(),
            cut: () => commands().cut(),
            duplicate: () => commands().duplicate(),
            edit: editSelected,
            nudge: (dx, dy) => commands().nudge(dx, dy),
            paste: () => commands().paste(),
            redo,
            remove: () => commands().remove(),
            undo,
            up: () => commands().up(),
          });
        }
      },
      { signal },
    );

    window.addEventListener("pointerdown", releaseTimeline, { capture: true, signal });

    window.addEventListener(
      "paste",
      (event: ClipboardEvent) => {
        pasteFiles(event, viewOnly(), (files) => commands().uploadTo(null, files));
      },
      { signal },
    );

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
      panTo,
      center,
      dead: (id: string) => cards().values.get(id)?.dead ?? null,
      hosts: box().hosts,
      move: (id: string, x: number, y: number): boolean =>
        studio.canvas([{ id, op: "move", x, y }]) === null,
      canvas: (ops: readonly CanvasOp[]): string | null => studio.canvas(ops),
      text: (edits: readonly TextEdit[]): void => applyText(edits),
      // An outside edit, as the room would deliver it: the agent origin
      // trips the remote arrival, so the canvas reloads what it touched.
      // No explicit changed here: the arrival already schedules it.
      agent: (edits: readonly TextEdit[]): boolean => studio.agentText(edits),
      agentCanvas: (ops: readonly CanvasOp[]): string | null => studio.agentCanvas(ops),
      note: () => studio.state().note,
      connectionId: () => studio.connectionId(),
      presence: () => studio.presence(),
      pick,
      revision: () => box().epoch,
      version: () => studio.version(),
      select,
      selected: () => ({ element: resolve(selection()), id: selectedId() }),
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
      undoAgent,
      reshot,
      unpicture: (id: string) => {
        writeCard(cards(), id, { shot: null });
      },
      quiescent: () => pickNext() === null,
      renderCounts,
      resetRenderCounts,
    };

    signal.addEventListener("abort", () => {
      dpr.removeEventListener("change", onDpr);
      playback.pause();
      box().shotWorker?.terminate();
      box().shotWorker = null;
      box().snapshots.dispose();
      window.clearTimeout(box().hoverTimer);
      window.clearTimeout(box().zoomTimer);
      window.clearTimeout(box().dragSend.timer);
    });
  });

  const state = studio.state();

  untrack(() => {
    const opening = cards().values.size === 0;
    const { created, lost } = syncCards(cards(), state.manifest.artboards, selectedId());
    const [first] = state.manifest.artboards;

    if (opening && first !== undefined && selectedId() === null) {
      queueMicrotask(() => select(first.id));
    }

    // Someone removed the selected artboard, or an undo took it back.
    if (lost) {
      queueMicrotask(() => select(null));
    }

    if (created) {
      // Writers ran before these records existed (boot selects before the
      // first records), so re-mirror the current sources onto newcomers.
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

  syncGuests(studio.presence(), cards());

  box().project.current = {
    assetsFor: (entry) => studio.assetsFor(entry, state.shown),
    compiled: state.compiled,
    exportBlock: (entry) => studio.exportBlock(entry),
    exportBlockAll: () => studio.exportBlockAll(),
  };

  const selected = state.manifest.artboards.find((entry) => entry.id === selectedId()) ?? null;

  const picked = resolve(selection());
  const backed = viewOnly();
  const { undoable } = state;
  const { redoable } = state;
  const isDark = dark();

  const { code, file, layout, own, tree } = layerView(
    box().model,
    state.files,
    backed ? null : selected,
    commands,
  );

  const panels = screen.panels();
  const lost = lostText();

  return (
    <main {...stylex.attrs(styles.root)} data-studio="">
      <header {...stylex.attrs(styles.header)}>
        <h1 {...stylex.attrs(styles.name)}>Studio</h1>
        <Tooltip>
          <TooltipTrigger
            aria-label="Undo"
            class={undoable ? headerIconButton : headerIconButtonDisabled}
            data-undo=""
            disabled={!undoable}
            onclick={() => {
              undo();
            }}
            type="button"
          >
            <Icon icon={Undo2} />
          </TooltipTrigger>
          <TooltipContent class={tooltipContent()}>Undo</TooltipContent>
        </Tooltip>
        <Tooltip>
          <TooltipTrigger
            aria-label="Redo"
            class={redoable ? headerIconButton : headerIconButtonDisabled}
            data-redo=""
            disabled={!redoable}
            onclick={() => {
              redo();
            }}
            type="button"
          >
            <Icon icon={Redo2} />
          </TooltipTrigger>
          <TooltipContent class={tooltipContent()}>Redo</TooltipContent>
        </Tooltip>
        {state.agentUndoable ? (
          <Tooltip>
            <TooltipTrigger
              aria-label="Undo what the agent did"
              class={headerIconButton}
              data-undo-agent=""
              onclick={() => {
                undoAgent();
              }}
              type="button"
            >
              <Icon icon={History} />
            </TooltipTrigger>
            <TooltipContent class={tooltipContent()}>Undo what the agent did</TooltipContent>
          </Tooltip>
        ) : null}
        {state.note ? (
          <span {...stylex.attrs(styles.status)} role="status" title={state.note}>
            {state.note}
          </span>
        ) : (
          <span {...stylex.attrs(styles.status)} role="status" />
        )}
        {backed ? null : <ShortcutHelp />}
        {backed ? null : (
          <ExportButton
            key="export"
            artboards={state.manifest.artboards}
            build={box().project}
            files={studio.exportFiles()}
            selected={selectedId()}
            time={timeOf}
          />
        )}
        <Tooltip>
          <TooltipTrigger
            aria-label={isDark ? "Switch to light theme" : "Switch to dark theme"}
            class={headerIconButton}
            data-theme-toggle=""
            onclick={() => {
              const next = !dark();

              dark.set(next);
              storeTheme(next);
            }}
            type="button"
          >
            <Icon icon={isDark ? Sun : Moon} />
          </TooltipTrigger>
          <TooltipContent class={tooltipContent()}>
            {isDark ? "Switch to light theme" : "Switch to dark theme"}
          </TooltipContent>
        </Tooltip>
      </header>
      {backed ? <p {...stylex.attrs(styles.notice)}>{noteText}</p> : null}
      <LostTextNotice hidden={backed} lost={lost} onDismiss={() => lostText.set(null)} />
      {/* Keys keep the canvas and its frames in place when a neighbor comes
          or goes: a node moved into a new parent reloads every frame in it. */}
      <div {...stylex.attrs(styles.main)} key="main">
        {panels.layers ? (
          <Layers
            key="layers"
            artboards={state.manifest.artboards}
            code={code}
            element={own}
            layers={tree}
            onClose={() => screen.openLayers(false)}
            onHold={(start) => hold(file, start)}
            onHover={(start) => direct().hover(start)}
            onMove={(start, to, place) => commands().move(start, to, place)}
            onPick={(start) => {
              const board = boardNow();

              if (board) {
                selectElement(board.file, start);
              }
            }}
            onNothing={() => commands().refuseRemove()}
            onRemove={(start) => commands().remove(start)}
            onRemoveArtboard={(id) => {
              // The keys can stand on a row nobody chose.
              if (id === selectedId() && box().chosen === "artboard") {
                commands().artboard.remove(id);
              } else {
                commands().refuseRemove();
              }
            }}
            onRename={(id, name) => commands().artboard.rename(id, name)}
            onSelect={(id) => {
              const board = studio.state().manifest.artboards.find((entry) => entry.id === id);

              if (board && !inViewport(board, box().viewport)) {
                panTo(id);
              }

              choose(id);
            }}
            selected={selectedId()}
          />
        ) : null}
        <div {...stylex.attrs(styles.column)} key="column" style={{ flexGrow: 1 }}>
          <div
            {...stylex.attrs(styles.stage)}
            key="stage"
            ondragleave={() => draggingFiles.set(false)}
            ondragover={(event: DragEvent) => {
              // Artboards stop their own drags, so only bare canvas arrives
              // here: the note says to drop it on an artboard instead.
              if ([...(event.dataTransfer?.types ?? [])].includes("Files")) {
                event.preventDefault();
                draggingFiles.set(true);
              }
            }}
            ondrop={(event: DragEvent) => {
              event.preventDefault();
              draggingFiles.set(false);
            }}
          >
            <InfiniteCanvas
              key="canvas"
              actions={actions}
              artboards={state.manifest.artboards}
              cards={cards()}
              flat={flat}
              pan={pan}
              pinned={editing()}
              project={box().project}
              selected={selectedId()}
              viewOnly={viewOnly}
              zoom={zoom}
            />
            {backed ? null : (
              <StageChrome
                disabled={selected === null}
                layersOpen={panels.layers}
                onArtboard={(kind) => commands().artboard.add(kind)}
                onInsert={(kind) => commands().insert(kind)}
                onMedia={(kind) => commands().upload(kind)}
                onShowLayers={() => screen.openLayers(true)}
              />
            )}
            <StageStatus backed={backed} dragging={draggingFiles()} uploads={state.uploads} />
          </div>
          {selected && !backed ? (
            <Timeline
              key={`timeline:${selected.id}`}
              artboard={selected}
              element={picked}
              files={state.shown}
              onDuration={setDuration}
              onHold={hold}
              onPreview={previewSource}
              onWrite={writeSource}
              playback={playback}
              tag={studio.tag()}
            />
          ) : null}
        </div>
        {panels.properties ? (
          <RightPanel
            key="panel"
            inspector={{
              artboard: commands().artboard,
              board: selected,
              element: picked,
              identity: identityOf(selection()),
              files: state.shown,
              layout,
              mediaUrl: (path) => studio.mediaDataUrl(path),
              onAlt: (value) => commands().setAlt(value),
              onAudioProp: (prop, value) => commands().setAudioProp(prop, value),
              onReplace: () => {
                const boardCode = picked ? String(state.shown.get(picked.file) ?? "") : "";

                const accept =
                  picked && mediaKind(boardCode, picked.source.start) === "sound"
                    ? "audio/*"
                    : "image/*";

                void chooseFiles(accept, false).then((chosen) => {
                  const [first] = chosen;

                  if (first) {
                    commands().replaceSelected(first);
                  }
                });
              },
              onStyle: (id, property, value) => commands().style(id, property, value),
              onStyles: (change) => commands().styles(change),
              onText: (value, base) => {
                box().field = null;
                editText(value, base, selection());
              },
              onTyping: (draft) => {
                const at = selection();
                box().field = draft && at ? { ...draft, at } : null;
              },
            }}
          />
        ) : null}
      </div>
    </main>
  );
};
