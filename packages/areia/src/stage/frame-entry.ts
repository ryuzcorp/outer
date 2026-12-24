/**
 * The studio side of the stage. This module runs *inside* a sandboxed iframe
 * on an opaque origin (`sandbox="allow-scripts"`, never `allow-same-origin`)
 * and talks to the editor only through the typed protocol in `protocol.ts`.
 *
 * It is bundled to one classic script (`public/areia-frame.min.js`) loaded
 * by reference from the frame page on its own hostname: classic scripts
 * need no CORS, so the opaque origin can still load its own code but
 * nothing else.
 */

import * as ilha from "ilha";

import { runEntry } from "../compiler/run.ts";
import { SOURCE_ATTRIBUTE } from "../project.ts";
import { readAudio } from "./audio.ts";
import { clipOffset } from "./clips.ts";
import { createClock } from "./clock.ts";
import type { Clock } from "./clock.ts";
import { MAX_PICTURE_SIDE, MAX_SHOT_PIXELS, parseEditorMessage } from "./protocol.ts";
import type { EditorMessage, FrameBox, FrameMessage, FrameStyle } from "./protocol.ts";
import { createSurface, mediaReady, settledTime } from "./render.ts";
import type { Surface } from "./render.ts";

interface PaintCanvas extends HTMLCanvasElement {
  readonly requestPaint: () => void;
  onpaint: ((event: Event) => void) | null;
}

interface PaintContext extends CanvasRenderingContext2D {
  readonly drawElementImage: (element: Element, dx: number, dy: number) => void;
}

const boxOf = (element: Element | null): FrameBox | null => {
  if (!element) {
    return null;
  }

  const rect = element.getBoundingClientRect();

  return { height: rect.height, width: rect.width, x: rect.x, y: rect.y };
};

const pixelsOf = (value: string, fallback: number): number => {
  // Computed lengths arrive as `px` (or the `normal` keyword, handled by
  // the caller): match the number out instead of prefix-parsing the raw.
  const match = /^(?<amount>-?\d+(?:\.\d+)?)px$/u.exec(value.trim());
  const parsed = match?.groups?.amount === undefined ? Number.NaN : Number(match.groups.amount);

  return Number.isFinite(parsed) ? parsed : fallback;
};

/**
 * How the element looks, resolved to pixels. Keywords resolve the way the
 * overlay paints them: `normal` line height tracks the font size, `normal`
 * letter spacing is zero. Every number has a sane fallback, so the answer
 * always validates and a refused `measured` never strands an overlay open.
 */
const styleOf = (element: Element | null): FrameStyle | null => {
  if (!element) {
    return null;
  }

  const css = getComputedStyle(element);
  const fontSize = Math.max(1, pixelsOf(css.fontSize, 16));

  const lineHeight =
    css.lineHeight === "normal" ? fontSize * 1.2 : Math.max(0, pixelsOf(css.lineHeight, fontSize));

  return {
    color: css.color,
    fontFamily: css.fontFamily,
    fontSize,
    fontStyle: css.fontStyle,
    fontWeight: css.fontWeight,
    letterSpacing: css.letterSpacing === "normal" ? 0 : pixelsOf(css.letterSpacing, 0),
    lineHeight,
    paddingBottom: pixelsOf(css.paddingBottom, 0),
    paddingLeft: pixelsOf(css.paddingLeft, 0),
    paddingRight: pixelsOf(css.paddingRight, 0),
    paddingTop: pixelsOf(css.paddingTop, 0),
    textAlign: css.textAlign,
  };
};

/**
 * Elements the editor hid while their text is edited in editor DOM above
 * the frame. `visibility` keeps every box exactly where it was, so hiding
 * never moves the layout; the overlay paints the only visible copy.
 */
let hidden: HTMLElement[] = [];

const applyConceal = (mark: string, copy: number): Element | null => {
  const element = copiesOf(mark)[copy] ?? null;

  if (element instanceof HTMLElement) {
    // Inline style beats project rules without touching them: the restore
    // below removes exactly what this set.
    element.style.visibility = "hidden";
    hidden.push(element);
  }

  return element;
};

const applyReveal = (): void => {
  for (const element of hidden) {
    element.style.visibility = "";
  }

  hidden = [];
};

const copiesOf = (mark: string): Element[] => {
  const [file, start] = mark.split(/:(?=[^:]*$)/u);

  if (file === undefined || start === undefined) {
    return [];
  }

  return [
    ...document.querySelectorAll(
      `[${SOURCE_ATTRIBUTE}="${CSS.escape(file)}:${CSS.escape(start)}"]`,
    ),
  ];
};

/** Everything the frame knows after a `load`. */
interface Loaded {
  readonly token: string;
  unmount: (() => void) | undefined;
  clock: Clock | null;
  time: number;
  playing: boolean;
  playHandle: number;
  /** The artboard's own size; a full-length picture grows past it. */
  readonly width: number;
  readonly height: number;
  /** Imported files back from their data URLs, to name a sound by its file. */
  readonly files: ReadonlyMap<string, string>;
}

const post = (message: FrameMessage, transfer?: Transferable[]): void =>
  window.parent.postMessage(message, "*", transfer);

const fail = (loaded: Loaded | null, message: string): void => {
  if (loaded) {
    post({ kind: "frame-error", message, token: loaded.token });
  }
};

const animations = (): Animation[] => [...document.getAnimations()];

const pauseAll = (): void => {
  for (const animation of animations()) {
    animation.pause();
  }
};

const unpauseAll = (): void => {
  for (const animation of animations()) {
    if (animation instanceof CSSAnimation) {
      animation.play();
    }
  }
};

/**
 * Freeze CSS animations at the shot time, floored past the first frames:
 * an entrance photographed before it appears captures a blank, while the
 * live frame the picture stands in for has played by capture time. The JS
 * clock seeks to the exact time separately; CSS has no sub-frame clock.
 */
const MIN_CSS_MS = 300;

const seekCssTo = (ms: number): void => {
  const at = Math.max(ms, MIN_CSS_MS);

  for (const animation of animations()) {
    try {
      animation.pause();
      animation.currentTime = at;
    } catch {
      // Leave that animation where it is.
    }
  }
};

const stopPlay = (loaded: Loaded): void => {
  loaded.playing = false;
  cancelAnimationFrame(loaded.playHandle);
};

/** Hold `ms` on the page clock and on every stray animation. */
const seekTo = (loaded: Loaded, ms: number): void => {
  loaded.time = ms;
  loaded.clock?.seek(ms);
  pauseAll();
  loaded.clock?.seek(ms);
};

/**
 * Resolves once this frame has the artboard's size. The editor resizes the
 * hidden frame just before each picture, and the new size arrives here on
 * its own time: until then `100vh` still means the previous artboard.
 */
const sized = async (width: number, height: number): Promise<void> => {
  const fits = (): boolean =>
    Math.abs(window.innerWidth - width) <= 1 && Math.abs(window.innerHeight - height) <= 1;

  if (fits()) {
    return;
  }

  const gate = Promise.withResolvers<undefined>();

  const check = (): void => {
    if (fits()) {
      gate.resolve(undefined);
    }
  };

  window.addEventListener("resize", check);
  await gate.promise;
  window.removeEventListener("resize", check);
};

const snapshot = async (
  loaded: Loaded,
  stage: HTMLElement,
  scale: number,
  requestId: number,
): Promise<void> => {
  // SAFETY: CanvasRenderingContext2D exists in any browser; the shape only names the one property read below.
  const rendering = globalThis.CanvasRenderingContext2D as {
    prototype: object;
  };

  if (!("drawElementImage" in rendering.prototype)) {
    fail(loaded, "snapshots need Chrome or Edge 157 or later");

    return;
  }

  await sized(stage.clientWidth, stage.clientHeight);

  const width = Math.max(1, Math.round(stage.clientWidth * scale));
  const height = Math.max(1, Math.round(stage.clientHeight * scale));

  // SAFETY: requestPaint/onpaint exist on this canvas because it carries layoutsubtree/content=drawable, set below.
  const canvas = document.createElement("canvas") as PaintCanvas;
  canvas.width = width;
  canvas.height = height;
  canvas.setAttribute("layoutsubtree", "");
  canvas.setAttribute("content", "drawable");

  const holder = document.createElement("div");
  holder.setAttribute("drawable", "");
  // White like a page, so an artboard without a background still has a
  // picture; one that never painted stays transparent.
  holder.style.cssText = `position:relative;overflow:hidden;background:#fff;width:${String(stage.clientWidth)}px;height:${String(stage.clientHeight)}px;`;
  canvas.append(holder);
  canvas.style.cssText = "position:fixed;left:0;top:0;pointer-events:none;";
  document.body.append(canvas);

  const next = [...stage.childNodes];
  holder.append(...next);

  try {
    await document.fonts.ready;
    seekCssTo(loaded.time);
    loaded.clock?.seek(loaded.time);

    // Bitmaps decode asynchronously and would capture blank: wait for every
    // image in the moved subtree instead of waiting for animation frames.
    // No rAF and no idle callback anywhere here: a fully covered frame is
    // throttled to ~1Hz, so any frame-rate wait costs a second per picture.
    // Layout below flushes synchronously and requestPaint paints on demand,
    // which stays at 60fps as long as the hidden frame itself is painted.
    const images = [...holder.querySelectorAll("img")];
    await Promise.all(
      images.map(async (image) => {
        try {
          await image.decode();
        } catch {
          // A broken image decodes to nothing; the capture keeps it.
        }
      }),
    );

    // One computed-style read flushes the seeks and decodes above into a
    // laid-out subtree before the capture is requested.
    void getComputedStyle(holder).display;

    const gate = Promise.withResolvers<undefined>();

    const timer = setTimeout(() => gate.reject(new Error("snapshot timed out")), 10_000);

    canvas.onpaint = () => {
      clearTimeout(timer);
      gate.resolve(undefined);
    };

    canvas.requestPaint();
    await gate.promise;

    // The paint lands in the subtree's buffer; draw the whole artboard
    // scaled into the smaller bitmap. Without the transform the small
    // canvas crops to the top-left corner of the page.
    // SAFETY: getContext("2d") on a canvas always returns a 2d context; only drawElementImage is added by the cast.
    const paint = canvas.getContext("2d") as PaintContext;
    paint.setTransform(scale, 0, 0, scale, 0, 0);
    paint.drawElementImage(holder, 0, 0);

    // No toBlob: Chrome encodes it on the main thread as an idle task and
    // forces it only after a second, which stalled every picture up to a
    // second under contention. createImageBitmap copies off the paint
    // instead, in milliseconds, and the bitmap transfers to the editor
    // without a copy.
    const bitmap = await createImageBitmap(canvas);

    post(
      {
        bitmap,
        height,
        kind: "shot",
        requestId,
        token: loaded.token,
        width,
      },
      [bitmap],
    );
  } catch (error) {
    fail(loaded, error instanceof Error ? error.message : String(error));
  } finally {
    stage.append(...holder.childNodes);
    canvas.remove();
    unpauseAll();
    loaded.clock?.seek(loaded.time);
  }
};

const supportsElementImage = (): boolean => {
  // SAFETY: CanvasRenderingContext2D exists in any browser; the shape only names the one property read.
  const rendering = globalThis.CanvasRenderingContext2D as { prototype: object };

  return "drawElementImage" in rendering.prototype;
};

/** Hold everything on the stage at `ms`, script-driven animations included. */
const holdAt = (loaded: Loaded, stage: HTMLElement, ms: number): void => {
  seekTo(loaded, ms);

  for (const animation of stage.getAnimations({ subtree: true })) {
    if (animation instanceof CSSAnimation) {
      continue;
    }

    // SAFETY: animations found under the stage target elements or their pseudo-elements.
    const target = (animation.effect as KeyframeEffect | null)?.target;

    if (target) {
      animation.currentTime = ms - clipOffset(target);
    }
  }
};

/** Draw one export frame and post it back. */
const render = async (
  loaded: Loaded,
  stage: HTMLElement,
  surface: () => Surface,
  message: Extract<EditorMessage, { kind: "render" }>,
): Promise<void> => {
  const { requestId } = message;
  const { token } = loaded;

  try {
    if (!supportsElementImage()) {
      throw new Error("exporting needs Chrome or Edge 157 or later");
    }

    if (loaded.clock === null) {
      throw new Error("the artboard has not loaded");
    }

    stopPlay(loaded);
    await sized(loaded.width, loaded.height);
    const drawing = surface();
    stage.style.height = `${String(loaded.height)}px`;
    stage.style.background = message.transparent ? "transparent" : "#fff";

    const ms = message.ms ?? settledTime(stage, loaded.clock);
    holdAt(loaded, stage, ms);
    await mediaReady(stage, ms);

    if (message.full && stage.scrollHeight > loaded.height) {
      stage.style.height = `${String(stage.scrollHeight)}px`;
      holdAt(loaded, stage, ms);
      await mediaReady(stage, ms);
    }

    const width = Math.round(stage.clientWidth * message.scale);
    const height = Math.round(stage.clientHeight * message.scale);

    if (width > MAX_PICTURE_SIDE || height > MAX_PICTURE_SIDE || width * height > MAX_SHOT_PIXELS) {
      throw new Error(
        `a ${String(width)} by ${String(height)} picture is too large; pick a smaller size`,
      );
    }

    const bitmap = await drawing.draw(message.scale);

    post(
      {
        bitmap,
        height: bitmap.height,
        kind: "rendered",
        ok: true,
        requestId,
        token,
        width: bitmap.width,
      },
      [bitmap],
    );
  } catch (error) {
    post({
      error: (error instanceof Error ? error.message : String(error)).slice(0, 1024),
      kind: "rendered",
      ok: false,
      requestId,
      token,
    });
  }
};

/** List the artboard's sounds, naming an imported file by its project path. */
const listTracks = (loaded: Loaded, stage: HTMLElement, requestId: number): void => {
  const { token } = loaded;

  try {
    const tracks = readAudio(stage).map((track) => ({
      ...track,
      src: loaded.files.get(track.src) ?? track.src,
    }));

    post({ kind: "tracks", ok: true, requestId, token, tracks });
  } catch (error) {
    post({
      error: (error instanceof Error ? error.message : String(error)).slice(0, 1024),
      kind: "tracks",
      ok: false,
      requestId,
      token,
    });
  }
};

const load = async (
  loaded: Loaded | null,
  message: Extract<EditorMessage, { kind: "load" }>,
  stage: HTMLElement,
  style: HTMLStyleElement,
): Promise<Loaded> => {
  if (loaded) {
    stopPlay(loaded);
    loaded.unmount?.();
  }

  // A new build replaces the hidden node itself: forget the old one before
  // the mount, and hide the new copy after it renders below.
  applyReveal();

  const assets = new Map(Object.entries(message.assets));
  const modules = new Map(Object.entries(message.modules));
  style.textContent = message.css;

  stage.style.width = `${String(message.width)}px`;
  stage.style.height = `${String(message.height)}px`;

  const next: Loaded = {
    clock: null,
    files: new Map(Object.entries(message.assets).map(([path, url]) => [url, path])),
    height: message.height,
    width: message.width,
    playHandle: 0,
    playing: false,
    time: message.time,
    token: message.token,
    unmount: undefined,
  };

  let name = message.entry;

  // Running the project's file is inside the try as well: an artboard that
  // throws while loading answers with its error instead of not at all.
  try {
    // An artboard file default-exports a component; a composition works too,
    // with the manifest's size winning over its own.
    const entry = runEntry({ entry: message.entry, modules }, assets);
    // oxlint-disable-next-line anti-slop/no-runtime-typeof -- the module loader boundary: an artboard file default-exports a component (a function) or a composition (an object with a view).
    const isComponent = typeof entry === "function";

    // oxlint-disable-next-line anti-slop/no-runtime-typeof -- same loaded entry; a composition may carry its own name.
    if (!isComponent && typeof entry.name === "string") {
      ({ name } = entry);
    }

    const gate = Promise.withResolvers<undefined>();
    next.unmount = ilha.mount(stage, isComponent ? entry : entry.view, {
      onError: (error: Error) => gate.reject(error),
      onIdle: () => gate.resolve(undefined),
    });
    await gate.promise;
    // Strip where the frame mounts: project markup lands with its auditing
    // attributes, and the observer below covers whatever is set later.
    stripPings(stage);
    await document.fonts.ready;

    if (message.conceal !== null) {
      applyConceal(message.conceal.mark, message.conceal.copy);
    }
  } catch (error) {
    post({
      error: error instanceof Error ? error.message : String(error),
      kind: "loaded",
      ok: false,
      requestId: message.requestId,
      token: message.token,
    });

    return next;
  }

  next.clock = createClock(stage);
  seekTo(next, message.time);

  post({
    kind: "loaded",
    name,
    ok: true,
    requestId: message.requestId,
    token: message.token,
  });

  return next;
};

/**
 * Hyperlink auditing (`ping`) is the one exfil channel CSP cannot cover:
 * it fires on user activation and `connect-src` does not apply. Strip it
 * from every link where the frame mounts and whenever an attribute lands
 * later, and check the activation path itself in capture-phase listeners
 * registered here, before project code runs: a ping needs an activation,
 * so a link without one at dispatch sends nothing.
 */
const stripPings = (root: ParentNode): void => {
  for (const link of root.querySelectorAll("a[ping], area[ping]")) {
    link.removeAttribute("ping");
  }
};

const stripEventPings = (event: Event): void => {
  for (const node of event.composedPath()) {
    if (node instanceof HTMLAnchorElement || node instanceof HTMLAreaElement) {
      node.removeAttribute("ping");
    }
  }
};

const watchPings = (): void => {
  window.addEventListener("click", stripEventPings, true);
  window.addEventListener("auxclick", stripEventPings, true);
  window.addEventListener("keydown", stripEventPings, true);
  // Child list as well as attributes: project code may set `ping` while
  // the link is still detached and append it afterwards, in which case no
  // attribute mutation ever lands in the observed tree.
  new MutationObserver((mutations) => {
    for (const mutation of mutations) {
      if (mutation.type === "attributes" && mutation.attributeName === "ping") {
        // SAFETY: attribute mutations target elements, never other nodes.
        (mutation.target as Element).removeAttribute("ping");
      } else if (mutation.type === "childList") {
        for (const node of mutation.addedNodes) {
          if (node instanceof Element) {
            if (node.hasAttribute("ping")) {
              node.removeAttribute("ping");
            }

            stripPings(node);
          }
        }
      }
    }
  }).observe(document.documentElement, {
    attributeFilter: ["ping"],
    attributes: true,
    childList: true,
    subtree: true,
  });
};

const main = (): void => {
  watchPings();
  document.head.insertAdjacentHTML("beforeend", "<style>html, body { margin: 0; }</style>");
  const style = document.createElement("style");
  document.head.append(style);

  const stage = document.createElement("div");
  stage.style.cssText = "position:relative;overflow:hidden;";
  document.body.append(stage);

  let loaded: Loaded | null = null;
  /** One drawing surface per document, made by the first export frame. */
  let drawing: Surface | null = null;

  const surface = (): Surface => {
    drawing ??= createSurface(stage);

    return drawing;
  };

  /**
   * The latest load's token, kept ahead of the load itself: a slow boot
   * answers pings while it is still compiling, so the pool reads a living
   * frame as slow instead of recycling a healthy boot as silent. Only a
   * token holder ever gets a pong, so the boundary is unchanged.
   */
  let seen: string | null = null;

  // oxlint-disable-next-line eslint/complexity -- one branch per protocol message; the cases stay small on purpose, and splitting the dispatch would scatter it.
  const onMessage = (incoming: MessageEvent): void => {
    const message = parseEditorMessage(incoming.data);

    // The editor is the only one who knows the token; anything else is noise
    // from project code, devtools or another tab.
    if (!message || (seen !== null && message.token !== seen)) {
      return;
    }

    switch (message.kind) {
      case "load": {
        seen = message.token;
        void load(loaded, message, stage, style).then((next) => {
          loaded = next;

          if (next.unmount !== undefined) {
            // First content paint, fire-and-forget: the card keeps the idle
            // bitmap underneath until this lands, so a mounting frame never
            // flashes white. A throttled frame reports late; nothing waits.
            const mine = next;
            requestAnimationFrame(() => {
              if (loaded === mine) {
                post({ kind: "painted", token: mine.token });
              }
            });
          }

          return next;
        });
        break;
      }

      case "seek": {
        if (loaded) {
          stopPlay(loaded);
          seekTo(loaded, message.ms);
        }

        break;
      }

      case "play": {
        if (loaded) {
          stopPlay(loaded);
          const current = loaded;
          const { end, from, loop } = message;
          const started = performance.now();
          current.playing = true;

          const tick = (now: number): void => {
            if (!current.playing) {
              return;
            }

            const at = from + Math.max(0, now - started);
            seekTo(current, loop ? at % end : Math.min(at, end));

            if (loop || at < end) {
              current.playHandle = requestAnimationFrame(tick);
            } else {
              current.playing = false;
            }
          };

          current.playHandle = requestAnimationFrame(tick);
        }

        break;
      }

      case "freeze": {
        if (loaded) {
          stopPlay(loaded);
          pauseAll();
        }

        break;
      }

      case "thaw": {
        if (loaded) {
          loaded.clock?.seek(loaded.time);
          unpauseAll();
        }

        break;
      }

      case "hit-test": {
        if (loaded) {
          const element = document
            .elementFromPoint(message.x, message.y)
            ?.closest(`[${SOURCE_ATTRIBUTE}]`);

          const mark = element?.getAttribute(SOURCE_ATTRIBUTE) ?? null;
          const copies = mark ? copiesOf(mark) : [];
          const copy = mark && element ? copies.indexOf(element) : 0;
          post({
            box: boxOf(element ?? null),
            copy: Math.max(0, copy),
            kind: "hit",
            mark,
            requestId: message.requestId,
            token: loaded.token,
          });
        }

        break;
      }

      case "measure": {
        if (loaded) {
          const element = copiesOf(message.mark)[message.copy] ?? null;

          post({
            box: boxOf(element),
            kind: "measured",
            requestId: message.requestId,
            style: styleOf(element),
            token: loaded.token,
          });
        }

        break;
      }

      case "conceal": {
        if (loaded) {
          applyConceal(message.mark, message.copy);
          post({ kind: "concealed", requestId: message.requestId, token: loaded.token });
        }

        break;
      }

      case "reveal": {
        applyReveal();

        break;
      }

      // Text is edited in editor DOM, never here: making a project
      // element contenteditable would hand pasted and typed secrets to
      // project code before the editor ever saw them. The editor sends
      // only the committed string back, as a load after the edit lands.
      case "snapshot": {
        if (loaded) {
          stopPlay(loaded);
          void snapshot(loaded, stage, message.scale, message.requestId);
        }

        break;
      }

      case "render": {
        if (loaded) {
          void render(loaded, stage, surface, message);
        }

        break;
      }

      case "tracks": {
        if (loaded) {
          listTracks(loaded, stage, message.requestId);
        }

        break;
      }

      case "ping": {
        if (seen !== null) {
          post({ kind: "pong", requestId: message.requestId, token: seen });
        }

        break;
      }

      default: {
        break;
      }
    }
  };

  window.addEventListener("message", onMessage);
  // Post-load throws arrive muted ("Script error.", no thrown value) across
  // the opaque origin: the inbox still reports that the artboard threw, just
  // without its message. Render-time throws keep their message through the
  // loader instead.
  window.addEventListener("error", (event) => {
    fail(loaded, event.message || "project error");
  });

  post({ kind: "ready" });
};

main();
