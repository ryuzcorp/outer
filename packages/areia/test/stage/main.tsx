import { clipOffset, createClock, exportStill, exportVideo, readAudio } from "areia/stage";
import type { AudioTrack } from "areia/stage";
import { mount } from "ilha";

import { AreiaError } from "../../src/runtime/error.ts";
import { openStage } from "../../src/stage/stage.ts";
import type { Stage } from "../../src/stage/stage.ts";
import { viewOf } from "./views.tsx";

// SAFETY: the fixture page always renders a div with id root.
const root = document.querySelector("#root") as HTMLElement;

const composition = viewOf(new URLSearchParams(location.search).get("view") ?? "nested");

mount(root, composition.view);

const live = createClock(root);

let stage: Stage | undefined;

const blobToBase64 = (blob: Blob): Promise<string> => {
  const reader = new FileReader();
  const { promise, reject, resolve } = Promise.withResolvers<string>();
  reader.addEventListener("error", () => reject(reader.error));
  reader.addEventListener("load", () => resolve(String(reader.result).split(",", 2)[1] ?? ""));
  reader.readAsDataURL(blob);

  return promise;
};

const query = (selector: string): Element | null => root.querySelector(selector);

window.__areia = {
  click: (selector: string): void => {
    query(selector)?.dispatchEvent(new MouseEvent("click", { bubbles: true }));
  },
  freeze: (): void => {
    // Hold wall-clock time near zero so finished animations cannot vanish
    // before the first seek; every stop and seek sets absolute times anyway.
    for (const animation of document.getAnimations()) {
      animation.pause();
      animation.currentTime = 0;
    }
  },
  clipOffsetOf: (selector: string): number | null => {
    const element = query(selector);

    return element === null ? null : clipOffset(element);
  },
  disposeStage: (): void => {
    stage?.dispose();
    stage = undefined;
  },
  drawStage: async (ms: number): Promise<string> => {
    if (stage === undefined) {
      throw new Error("no open stage");
    }

    const canvas = await stage.draw(ms);
    const { promise, resolve } = Promise.withResolvers<Blob | null>();
    canvas.toBlob(resolve, "image/png");

    return blobToBase64((await promise) ?? new Blob());
  },
  exportStill: (name: string, at: number): Promise<string> =>
    exportStill({ at, composition: viewOf(name) }).then(blobToBase64),
  exportVideo: (name: string): Promise<string> =>
    exportVideo({
      bitrate: 500_000,
      codec: "avc",
      composition: viewOf(name),
    }).then(blobToBase64),
  exportVideoAborted: async (name: string): Promise<{ code: string; frames: number }> => {
    let frames = 0;
    const controller = new AbortController();

    try {
      await exportVideo({
        bitrate: 500_000,
        codec: "avc",
        composition: viewOf(name),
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
  openStage: async (name: string): Promise<void> => {
    stage?.dispose();
    stage = await openStage(viewOf(name));
  },
  readAudio: (): AudioTrack[] => readAudio(root),
  rect: (selector: string): { height: number; width: number } | null => {
    const box = query(selector)?.getBoundingClientRect();

    return box === undefined ? null : { height: box.height, width: box.width };
  },
  seekClock: (ms: number): void => {
    live.seek(ms);
  },
  stopAt: (ms: number): void => {
    // Local times first: the clock reveals clips level by level, so newly
    // appeared animations exist to commit. No cancel: cancelled CSS animations
    // regenerate from wall-clock time instead of staying frozen.
    live.seek(ms);

    for (const animation of document.getAnimations()) {
      if (animation instanceof CSSAnimation) {
        try {
          animation.commitStyles();
        } catch {
          // Hidden clips are not rendered; there is nothing to commit.
        }
      }
    }
  },
  stageRect: (selector: string): { height: number; width: number } | null => {
    const box = stage?.root.querySelector(selector)?.getBoundingClientRect();

    return box === undefined || box === null ? null : { height: box.height, width: box.width };
  },
  stageText: (selector: string): string | null =>
    stage?.root.querySelector(selector)?.textContent ?? null,
  stageVideoTime: (selector: string): number | null => {
    const video = stage?.root.querySelector(selector);

    return video instanceof HTMLVideoElement ? video.currentTime : null;
  },
  text: (selector: string): string | null => query(selector)?.textContent ?? null,
  videoTime: (selector: string): number | null => {
    const video = query(selector);

    return video instanceof HTMLVideoElement ? video.currentTime : null;
  },
};

declare global {
  interface Window {
    __areia: {
      readonly click: (selector: string) => void;
      readonly freeze: () => void;
      readonly clipOffsetOf: (selector: string) => number | null;
      readonly disposeStage: () => void;
      readonly drawStage: (ms: number) => Promise<string>;
      readonly exportStill: (name: string, at: number) => Promise<string>;
      readonly exportVideo: (name: string) => Promise<string>;
      readonly exportVideoAborted: (name: string) => Promise<{ code: string; frames: number }>;
      readonly openStage: (name: string) => Promise<void>;
      readonly readAudio: () => AudioTrack[];
      readonly rect: (selector: string) => { height: number; width: number } | null;
      readonly seekClock: (ms: number) => void;
      readonly stageRect: (selector: string) => { height: number; width: number } | null;
      readonly stageText: (selector: string) => string | null;
      readonly stageVideoTime: (selector: string) => number | null;
      readonly stopAt: (ms: number) => void;
      readonly text: (selector: string) => string | null;
      readonly videoTime: (selector: string) => number | null;
    };
  }
}
