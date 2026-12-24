/**
 * The playhead. The frame animates on its own clock; this side only tells it
 * where to start and follows along, so nothing here costs a frame a message
 * per paint.
 */
import { atom } from "ilha";
import type { AtomHandle } from "ilha";

import type { FrameHost } from "../studio/frames.ts";

export interface PlaybackDeps {
  readonly host: (id: string) => FrameHost | undefined;
  /** The time an artboard's frame and picture show. */
  readonly timeOf: (id: string) => number;
  readonly setTime: (id: string, ms: number) => void;
}

export interface Playback {
  /** The selected artboard's playhead, in ms. */
  readonly time: AtomHandle<number>;
  readonly playing: AtomHandle<boolean>;
  readonly seek: (id: string, ms: number) => void;
  /** Play from the playhead, or from the start when it sits at the end. */
  readonly play: (id: string, end: number, loop: boolean) => void;
  readonly pause: () => void;
  /** A frame finished a build: give it the playhead it may have missed. */
  readonly loaded: (id: string) => void;
  /**
   * The artboard's clock now ends at `end`. A page rests at its end, as it
   * looks once open; a playhead left elsewhere stays where it is.
   */
  readonly rest: (id: string, end: number) => void;
}

interface Run {
  readonly id: string;
  readonly from: number;
  readonly startedAt: number;
  readonly end: number;
  readonly loop: boolean;
  handle: number;
}

const createPlayback = (
  deps: PlaybackDeps,
  time: AtomHandle<number>,
  playing: AtomHandle<boolean>,
): Playback => {
  let run: Run | null = null;
  const ends = new Map<string, number>();

  const position = ({ end, from, loop, startedAt }: Run): number => {
    const at = from + performance.now() - startedAt;

    return loop ? at % end : Math.min(at, end);
  };

  const cancel = (): void => {
    if (run) {
      cancelAnimationFrame(run.handle);
      run = null;
      playing.set(false);
    }
  };

  const show = (id: string, ms: number): void => {
    time.set(ms);
    deps.setTime(id, ms);
    deps.host(id)?.seek(ms);
  };

  const pause = (): void => {
    if (run) {
      const { id } = run;
      const at = position(run);
      cancel();
      show(id, at);
    }
  };

  const tick = (): void => {
    if (!run) {
      return;
    }

    const at = position(run);

    if (!run.loop && at >= run.end) {
      pause();

      return;
    }

    time.set(at);
    run.handle = requestAnimationFrame(tick);
  };

  const start = (id: string, from: number, end: number, loop: boolean): void => {
    run = { end, from, handle: 0, id, loop, startedAt: performance.now() };
    deps.host(id)?.play(from, end, loop);
    run.handle = requestAnimationFrame(tick);
    playing.set(true);
  };

  return {
    loaded: (id) => {
      if (run?.id === id) {
        deps.host(id)?.play(position(run), run.end, run.loop);
      } else {
        deps.host(id)?.seek(deps.timeOf(id));
      }
    },
    pause,
    play: (id, end, loop) => {
      pause();
      // Half a millisecond absorbs the rounding of a time set to the end.
      start(id, time() >= end - 0.5 ? 0 : time(), end, loop);
    },
    playing,
    rest: (id, end) => {
      const before = ends.get(id);
      ends.set(id, end);

      if (before === end || run?.id === id) {
        return;
      }

      // Never placed before, or still where the old end was.
      if (before === undefined ? time() === 0 : time() >= before - 0.5) {
        show(id, end);
      }
    },
    seek: (id, ms) => {
      if (run?.id === id) {
        cancel();
      } else {
        pause();
      }

      show(id, ms);
    },
    time,
  };
};

export const usePlayback = (deps: PlaybackDeps): Playback => {
  const time = atom(0);
  const playing = atom(false);

  const playback = atom.lazy(() => createPlayback(deps, time, playing), { snapshot: false });

  return playback();
};
