/**
 * The frame an export is drawn in: a sandboxed artboard frame like every
 * other, on its own pool hostname, so project code never runs in the editor.
 */

import type { CompiledProject } from "areia/compiler";
import type { Artboard, AudioTrack } from "areia/stage";

import { FRAME_CSP, acquireFrameId, frameUrl, releaseFrameId } from "../studio/artboard.ts";
import { FrameHost, HANG_RETIRED } from "../studio/frames.ts";
import type { RenderRequest } from "../studio/frames.ts";
import { ArtboardShotError } from "../studio/shot-error.ts";
import { ExportError } from "./errors.ts";

export interface ExportSource {
  readonly artboard: Artboard;
  readonly compiled: CompiledProject;
  readonly assets: ReadonlyMap<string, string>;
}

export interface ExportFrame {
  readonly render: (request: Omit<RenderRequest, "width" | "height">) => Promise<ImageBitmap>;
  readonly sounds: () => Promise<readonly AudioTrack[]>;
  readonly dispose: () => void;
}

const STOPPED =
  "This artboard stopped answering while it was drawn. Check it for an endless loop, then try again.";

const FLOODED =
  "This artboard kept flooding Studio with messages and was stopped. Check it for a loop that posts them, then try again.";

const HIDDEN =
  "The export stopped because this tab was hidden. Keep Studio in front and try again.";

/**
 * A browser paints a hidden tab about never, so an export there cannot
 * finish: stop it and say why. Returns what undoes the watch.
 */
export const stopWhenHidden = (controller: AbortController): (() => void) => {
  const check = (): void => {
    if (document.hidden) {
      controller.abort(new ExportError(HIDDEN));
    }
  };

  document.addEventListener("visibilitychange", check);
  check();

  return () => document.removeEventListener("visibilitychange", check);
};

/**
 * Boot a frame and load the artboard into it, ready to draw. `signal` stops
 * it at any point: the frame goes, and its pending work with it.
 */
export const openExportFrame = async (
  { artboard, assets, compiled }: ExportSource,
  time: number,
  signal: AbortSignal,
): Promise<ExportFrame> => {
  signal.throwIfAborted();
  const width = Math.max(1, Math.round(artboard.width));
  const height = Math.max(1, Math.round(artboard.height));
  const slot = acquireFrameId();

  const iframe = document.createElement("iframe");
  iframe.setAttribute("sandbox", "allow-scripts");
  iframe.setAttribute("csp", FRAME_CSP);
  iframe.tabIndex = -1;
  iframe.dataset.exportFrame = "";
  iframe.style.cssText = `display:block;border:0;width:${String(width)}px;height:${String(height)}px;`;
  iframe.src = frameUrl(slot);

  // A frame that is covered or see-through is painted once a second. The
  // export dialog sits in the top layer, so the frame goes above it there,
  // at an opacity nobody sees.
  const holder = document.createElement("div");
  holder.popover = "manual";
  holder.inert = true;
  holder.setAttribute("aria-hidden", "true");
  holder.style.cssText =
    "position:fixed;inset:0 auto auto 0;margin:0;padding:0;border:0;background:none;overflow:visible;opacity:0.002;pointer-events:none;";
  holder.append(iframe);
  document.body.append(holder);
  holder.showPopover();

  /** Why the host gave up on the frame, once it has. */
  let retired: string | null = null;

  const host = new FrameHost(iframe, {
    flood: "kill",
    // Whatever was waiting fails with it, and reports the failure itself.
    onDead: (message) => {
      retired = message === HANG_RETIRED ? STOPPED : FLOODED;
    },
    onFailed: () => null,
    watch: false,
  });

  let wedged = false;
  let gone = false;
  const aborted = Promise.withResolvers<never>();
  // Heard by whichever step is racing it; alone it must not report.
  aborted.promise.catch(() => null);

  const dispose = (): void => {
    if (gone) {
      return;
    }

    gone = true;
    signal.removeEventListener("abort", stop);
    host.dispose();
    holder.remove();
    releaseFrameId(slot, wedged);
  };

  const stop = (): void => {
    aborted.reject(signal.reason);
    dispose();
  };

  signal.addEventListener("abort", stop, { once: true });

  /** One step of the frame's work; its failure comes back as a sentence. */
  const step = async <A>(work: Promise<A>): Promise<A> => {
    try {
      return await Promise.race([work, aborted.promise]);
    } catch (error) {
      signal.throwIfAborted();
      // A frame that broke or went quiet may still be spinning.
      wedged = true;

      const said =
        error instanceof ArtboardShotError
          ? `This artboard could not be drawn: ${error.message}`
          : STOPPED;

      throw new ExportError(retired ?? said, { cause: error });
    }
  };

  try {
    await step(host.want({ artboard, assets, compiled, conceal: null, time }));
  } catch (error) {
    dispose();
    throw error;
  }

  return {
    dispose,
    render: (request) =>
      step(
        host.render({
          ...request,
          height: Math.max(1, Math.round(height * request.scale)),
          width: Math.max(1, Math.round(width * request.scale)),
        }),
      ),
    sounds: () => step(host.sounds()),
  };
};
