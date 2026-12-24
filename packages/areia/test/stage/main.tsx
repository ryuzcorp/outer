import { clipOffset, createClock, readAudio } from "areia/stage";
import type { AudioTrack } from "areia/stage";
import { encodeVideo } from "areia/stage/export";
import { mount } from "ilha";

import { AreiaError } from "../../src/runtime/error.ts";
import { syncVideo } from "../../src/stage/render.ts";
import { viewOf } from "./views.tsx";

// SAFETY: the fixture page always renders a div with id root.
const root = document.querySelector("#root") as HTMLElement;

const composition = viewOf(new URLSearchParams(location.search).get("view") ?? "nested");

mount(root, composition.view);

const live = createClock(root);

const blobToBase64 = (blob: Blob): Promise<string> => {
  const reader = new FileReader();
  const { promise, reject, resolve } = Promise.withResolvers<string>();
  reader.addEventListener("error", () => reject(reader.error));
  reader.addEventListener("load", () => resolve(String(reader.result).split(",", 2)[1] ?? ""));
  reader.readAsDataURL(blob);

  return promise;
};

const query = (selector: string): Element | null => root.querySelector(selector);

/** A video of flat frames with the page's own sounds. */
const encode = (
  options: { readonly onFrame?: (done: number) => void; readonly signal?: AbortSignal } = {},
): Promise<Blob> => {
  const canvas = new OffscreenCanvas(composition.width, composition.height);

  return encodeVideo({
    ...options,
    bitrate: 500_000,
    draw: (ms: number) => {
      const context = canvas.getContext("2d");

      if (context !== null) {
        context.fillStyle = `hsl(${String(ms / 10)} 80% 50%)`;
        context.fillRect(0, 0, canvas.width, canvas.height);
      }

      return createImageBitmap(canvas);
    },
    duration: composition.duration,
    frameRate: composition.frameRate,
    height: composition.height,
    sound: (src: string) => fetch(src).then((response) => response.arrayBuffer()),
    tracks: readAudio(root),
    width: composition.width,
  });
};

window.__areia = {
  click: (selector: string): void => {
    query(selector)?.dispatchEvent(new MouseEvent("click", { bubbles: true }));
  },
  freeze: (): void => {
    // Hold wall-clock time near zero so finished animations cannot vanish
    // before the first seek; every seek sets absolute times anyway.
    for (const animation of document.getAnimations()) {
      animation.pause();
      animation.currentTime = 0;
    }
  },
  clipOffsetOf: (selector: string): number | null => {
    const element = query(selector);

    return element === null ? null : clipOffset(element);
  },
  encodeVideo: (): Promise<string> => encode().then(blobToBase64),
  encodeVideoAborted: async (): Promise<{ code: string; frames: number }> => {
    let frames = 0;
    const controller = new AbortController();

    try {
      await encode({
        onFrame: (done) => {
          frames = done;

          if (done === 3) {
            controller.abort();
          }
        },
        signal: controller.signal,
      });

      return { code: "NO_ABORT", frames };
    } catch (error) {
      return {
        code: error instanceof AreiaError ? error.code : "UNKNOWN",
        frames,
      };
    }
  },
  readAudio: (): AudioTrack[] => readAudio(root),
  rect: (selector: string): { height: number; width: number } | null => {
    const box = query(selector)?.getBoundingClientRect();

    return box === undefined ? null : { height: box.height, width: box.width };
  },
  seekClock: (ms: number): void => {
    live.seek(ms);
  },
  syncVideo: async (selector: string, ms: number): Promise<number | null> => {
    const video = query(selector);

    if (!(video instanceof HTMLVideoElement)) {
      return null;
    }

    live.seek(ms);
    await syncVideo(video, ms);

    return video.currentTime;
  },
  text: (selector: string): string | null => query(selector)?.textContent ?? null,
};

declare global {
  interface Window {
    __areia: {
      readonly click: (selector: string) => void;
      readonly freeze: () => void;
      readonly clipOffsetOf: (selector: string) => number | null;
      readonly encodeVideo: () => Promise<string>;
      readonly encodeVideoAborted: () => Promise<{ code: string; frames: number }>;
      readonly readAudio: () => AudioTrack[];
      readonly rect: (selector: string) => { height: number; width: number } | null;
      readonly seekClock: (ms: number) => void;
      readonly syncVideo: (selector: string, ms: number) => Promise<number | null>;
      readonly text: (selector: string) => string | null;
    };
  }
}
