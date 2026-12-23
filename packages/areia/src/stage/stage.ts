import { mount } from "ilha";

import type { Composition } from "../runtime/composition.ts";
import { AreiaError } from "../runtime/error.ts";
import { clipOffset } from "./clips.ts";
import { createClock } from "./clock.ts";

export interface Stage {
  readonly draw: (ms: number) => Promise<HTMLCanvasElement>;
  readonly dispose: () => void;
  readonly root: Element;
}

interface PaintCanvas extends HTMLCanvasElement {
  readonly requestPaint: () => void;
  onpaint: ((event: Event) => void) | null;
}

interface PaintContext extends CanvasRenderingContext2D {
  readonly drawElementImage: (element: Element, dx: number, dy: number) => void;
}

const paint = (
  canvas: HTMLCanvasElement,
  stage: HTMLElement,
  at: number,
): Promise<HTMLCanvasElement> => {
  // SAFETY: this canvas carries layoutsubtree/content=drawable, so Chromium exposes requestPaint/onpaint on it.
  const paintCanvas = canvas as PaintCanvas;
  const gate = Promise.withResolvers<HTMLCanvasElement>();
  const timeout = `timed out painting frame at ${String(at)}ms; keep the tab visible while exporting, a hidden tab stops painting`;

  const timer = setTimeout(() => {
    paintCanvas.onpaint = null;
    gate.reject(new AreiaError("RENDER_FAILED", timeout));
  }, 10_000);

  paintCanvas.onpaint = () => {
    clearTimeout(timer);
    paintCanvas.onpaint = null;

    try {
      // SAFETY: openStage rejects without drawElementImage, which implies a working 2d context.
      const context = paintCanvas.getContext("2d") as PaintContext;
      context.reset();
      context.drawElementImage(stage, 0, 0);
    } catch (error) {
      const detail = error instanceof Error ? error.message : String(error);
      const message = `failed painting frame at ${String(at)}ms: ${detail}`;
      gate.reject(new AreiaError("RENDER_FAILED", message));

      return;
    }

    gate.resolve(canvas);
  };

  paintCanvas.requestPaint();

  return gate.promise;
};

const waitForEvent = (target: EventTarget, name: string, message: string): Promise<null> => {
  const gate = Promise.withResolvers<null>();

  const timer = setTimeout(() => {
    gate.reject(new AreiaError("RENDER_FAILED", message));
  }, 10_000);

  const settle = (ok: boolean): void => {
    clearTimeout(timer);

    if (ok) {
      gate.resolve(null);
    } else {
      gate.reject(new AreiaError("RENDER_FAILED", message));
    }
  };

  target.addEventListener(name, () => settle(true), { once: true });
  target.addEventListener("error", () => settle(false), { once: true });

  return gate.promise;
};

const syncVideo = async (video: HTMLVideoElement, ms: number): Promise<void> => {
  video.muted = true;
  video.pause();
  const src = video.currentSrc || video.getAttribute("src") || "<unknown>";

  if (video.readyState < HTMLMediaElement.HAVE_CURRENT_DATA) {
    await waitForEvent(video, "loadeddata", `video ${src} never loaded`);
  }

  // Pipelines quantize to microseconds, and ms/1000 can land a hair below an
  // exact frame boundary; ceiling by 1µs so only float error moves us.
  const end = Number.isFinite(video.duration) ? video.duration : Infinity;
  const clamped = Math.min(Math.max((ms - clipOffset(video)) / 1000, 0), end);
  const time = Math.ceil(clamped * 1_000_000) / 1_000_000;

  if (Math.abs(video.currentTime - time) < 0.001) {
    return;
  }

  const message = `timed out seeking video ${src} to ${String(ms)}ms`;
  const seeked = waitForEvent(video, "seeked", message);
  video.currentTime = time;
  await seeked;
};

/** Mount `composition.view` once and return a stage that seeks it. */
export const openStage = async (composition: Composition): Promise<Stage> => {
  // SAFETY: openStage only runs in a browser, where the constructor exists.
  const rendering = globalThis.CanvasRenderingContext2D as {
    prototype: object;
  };

  if (!("drawElementImage" in rendering.prototype)) {
    const message =
      "exporting needs Chrome or Edge 157 or later (HTML-in-Canvas is unavailable in this browser)";

    throw new AreiaError("EXPORT_UNSUPPORTED", message);
  }

  const canvas = document.createElement("canvas");
  canvas.width = composition.width;
  canvas.height = composition.height;
  canvas.setAttribute("layoutsubtree", "");
  canvas.setAttribute("content", "drawable");
  canvas.style.cssText = "position:fixed;left:0;top:0;pointer-events:none;";
  const stage = document.createElement("div");
  stage.setAttribute("drawable", "");
  const size = `position:relative;overflow:hidden;width:${String(composition.width)}px;height:${String(composition.height)}px;`;
  stage.style.cssText = size;
  canvas.append(stage);
  document.body.append(canvas);
  let unmount: (() => void) | undefined;
  let mountError: AreiaError | null = null;

  try {
    const gate = Promise.withResolvers<null>();
    unmount = mount(stage, composition.view, {
      onError: (error: Error) => {
        const message = `mount failed: ${error.message}`;
        mountError ??= new AreiaError("RENDER_FAILED", message, {
          cause: error,
        });
        gate.reject(mountError);
      },
      onIdle: () => gate.resolve(null),
    });
    await gate.promise;
    await document.fonts.ready;
    await Promise.all(
      Array.from(stage.querySelectorAll("img"), async (img) => {
        const src = img.currentSrc || img.getAttribute("src") || "<unknown>";

        try {
          await img.decode();
        } catch {
          throw new AreiaError("RENDER_FAILED", `cannot decode image ${src}`);
        }
      }),
    );
  } catch (error) {
    unmount?.();
    canvas.remove();
    throw error;
  }

  const clock = createClock(stage);

  return {
    dispose: (): void => {
      unmount?.();
      canvas.remove();
    },
    draw: async (ms: number): Promise<HTMLCanvasElement> => {
      if (mountError !== null) {
        throw mountError;
      }

      clock.seek(ms);
      const videos = stage.querySelectorAll("video");
      await Promise.all(Array.from(videos, (video) => syncVideo(video, ms)));

      return paint(canvas, stage, ms);
    },
    root: stage,
  };
};
