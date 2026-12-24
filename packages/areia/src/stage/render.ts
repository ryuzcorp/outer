/**
 * Drawing an artboard for export. Runs inside the sandboxed frame: the
 * stage moves into one canvas once, and every frame of a run is drawn
 * through it at an exact time.
 */

import { clipOffset } from "./clips.ts";
import type { Clock } from "./clock.ts";

interface PaintCanvas extends HTMLCanvasElement {
  requestPaint: () => void;
  onpaint: ((event: Event) => void) | null;
}

interface PaintContext extends CanvasRenderingContext2D {
  readonly drawElementImage: (element: Element, dx: number, dy: number) => void;
}

/** A wait inside one frame ends before the editor's own deadline does. */
const WAIT_MS = 5000;

export interface Surface {
  /** The stage at its current size and time, `scale` pixels per CSS pixel. */
  readonly draw: (scale: number) => Promise<ImageBitmap>;
}

/** Move `stage` into a drawing canvas; it stays there for the whole run. */
export const createSurface = (stage: HTMLElement): Surface => {
  // SAFETY: requestPaint/onpaint exist on this canvas because it carries layoutsubtree/content=drawable.
  const canvas = document.createElement("canvas") as PaintCanvas;
  canvas.setAttribute("layoutsubtree", "");
  canvas.setAttribute("content", "drawable");
  canvas.style.cssText = "position:fixed;left:0;top:0;pointer-events:none;";
  stage.setAttribute("drawable", "");
  canvas.append(stage);
  document.body.append(canvas);

  return {
    draw: async (scale: number): Promise<ImageBitmap> => {
      const width = Math.max(1, Math.round(stage.clientWidth * scale));
      const height = Math.max(1, Math.round(stage.clientHeight * scale));

      if (canvas.width !== width || canvas.height !== height) {
        canvas.width = width;
        canvas.height = height;
      }

      const gate = Promise.withResolvers<undefined>();

      const timer = setTimeout(
        () => gate.reject(new Error("the artboard was not painted; keep the tab in front")),
        WAIT_MS,
      );

      canvas.onpaint = () => {
        canvas.onpaint = null;

        try {
          // SAFETY: a canvas with requestPaint has a 2d context with drawElementImage.
          const context = canvas.getContext("2d") as PaintContext;
          context.reset();
          context.setTransform(scale, 0, 0, scale, 0, 0);
          context.drawElementImage(stage, 0, 0);
          gate.resolve(undefined);
        } catch (error) {
          gate.reject(error);
        }
      };

      canvas.requestPaint();

      try {
        await gate.promise;
      } finally {
        clearTimeout(timer);
      }

      return createImageBitmap(canvas);
    },
  };
};

const settle = (target: EventTarget, name: string, message: string): Promise<undefined> => {
  const gate = Promise.withResolvers<undefined>();
  const timer = setTimeout(() => gate.reject(new Error(message)), WAIT_MS);

  target.addEventListener(
    name,
    () => {
      clearTimeout(timer);
      gate.resolve(undefined);
    },
    { once: true },
  );
  target.addEventListener(
    "error",
    () => {
      clearTimeout(timer);
      gate.reject(new Error(message));
    },
    { once: true },
  );

  return gate.promise;
};

/** Hold `video` on the picture it shows at `ms` of the timeline. */
export const syncVideo = async (video: HTMLVideoElement, ms: number): Promise<void> => {
  // Nothing to show, and nothing that would ever load.
  if (!video.hasAttribute("src") && video.querySelector("source") === null) {
    return;
  }

  video.muted = true;
  video.pause();

  if (video.readyState < HTMLMediaElement.HAVE_CURRENT_DATA) {
    video.preload = "auto";
    await settle(video, "loadeddata", "a video in this artboard never loaded");
  }

  // Pipelines quantize to microseconds, and ms/1000 can land a hair below an
  // exact frame boundary; ceiling by 1µs so only float error moves us.
  const end = Number.isFinite(video.duration) ? video.duration : Infinity;
  const clamped = Math.min(Math.max((ms - clipOffset(video)) / 1000, 0), end);
  const time = Math.ceil(clamped * 1_000_000) / 1_000_000;

  if (Math.abs(video.currentTime - time) < 0.001) {
    return;
  }

  const seeked = settle(video, "seeked", "a video in this artboard could not be seeked");
  video.currentTime = time;
  await seeked;
};

/** Resolves once everything on the stage can be painted as it is at `ms`. */
export const mediaReady = async (stage: HTMLElement, ms: number): Promise<void> => {
  await Promise.all(Array.from(stage.querySelectorAll("video"), (video) => syncVideo(video, ms)));
  // Laying out asks for the fonts of text that just became visible.
  void stage.offsetHeight;
  await document.fonts.ready;
  await Promise.all(
    Array.from(stage.querySelectorAll("img"), async (image) => {
      // A lazy image below the frame's edge would never start loading.
      image.loading = "eager";

      try {
        await image.decode();
      } catch {
        // A broken image paints as broken, the way the canvas shows it.
      }
    }),
  );
};

/** Latest start or end of anything that enters, as things stand now. */
const lastEntrance = (stage: HTMLElement): number => {
  let last = 0;

  for (const clip of stage.querySelectorAll<HTMLElement>("[data-areia-clip]")) {
    const start = Number(clip.dataset["areiaClipStart"]);
    last = Math.max(last, clipOffset(clip) + start);
  }

  for (const animation of stage.getAnimations({ subtree: true })) {
    const { effect } = animation;

    if (!(effect instanceof KeyframeEffect)) {
      continue;
    }

    const { target } = effect;

    // A clip's own animations hide it again when its window closes.
    if (target === null || target.matches("[data-areia-clip]")) {
      continue;
    }

    const { delay = 0, endTime } = effect.getComputedTiming();
    const end = Number(endTime);

    // An endless animation has entered once it starts.
    last = Math.max(last, clipOffset(target) + (Number.isFinite(end) ? end : delay));
  }

  return last;
};

/**
 * The first moment every entrance has played, for a picture of an artboard
 * that has no timeline of its own.
 */
export const settledTime = (stage: HTMLElement, clock: Clock): number => {
  let at = 0;

  // Seeking reveals clips, and only then do their animations exist.
  for (let round = 0; round < 16; round += 1) {
    clock.seek(at);
    const next = Math.min(lastEntrance(stage), 3_600_000);

    if (next <= at) {
      break;
    }

    at = next;
  }

  return at;
};
