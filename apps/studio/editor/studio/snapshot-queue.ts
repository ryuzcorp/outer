/**
 * The picture pool: three hidden frames photographing idle artboards, one
 * job at a time, FIFO. A picture that misses its deadline costs the frame:
 * the artboard retries in a fresh one. If the frame did not even answer a
 * ping, the artboard is to blame, and after two such frames it gets its own
 * error card with Reload.
 */

import { FRAME_CSP, acquireFrameId, frameUrl, releaseFrameId } from "./artboard.ts";
import { FrameHost } from "./frames.ts";
import type { FrameLoad } from "./frames.ts";
import { ArtboardShotError } from "./shot-error.ts";

/** One fixed deadline for a whole attempt; a picture takes about 30 ms. */
const SHOT_TIMEOUT_MS = 3000;

/** A ping waits this long: a living frame answers in milliseconds. */
const PING_TIMEOUT_MS = 300;

/** Fixed pause before a retry, so the pool never hot-spins a slow frame. */
const RETRY_DELAY_MS = 500;

/** Silent fresh frames before an artboard owns the failure. */
const MAX_SILENT_FRAMES = 2;

interface Pending {
  readonly job: FrameLoad;
  readonly scale: number;
  /** Fresh frames this artboard already silenced. */
  readonly silent: number;
  readonly notBefore: number;
  readonly resolve: (bitmap: ImageBitmap) => void;
  readonly reject: (error: Error) => void;
}

interface Worker {
  busy: boolean;
  host: FrameHost | null;
  iframe: HTMLIFrameElement | null;
  slot: string | null;
}

const silent = (): undefined => undefined;

export class SnapshotQueue {
  /** True after dispose: late rejections are teardown, not failures. */
  closed = false;
  /** Runs when a worker frees up: the studio picks the next board then. */
  onFree: () => void = silent;
  private readonly workers: Worker[] = [];
  private readonly pending: Pending[] = [];

  constructor() {
    // Three frames: the hundred-artboard measure stops improving past three.
    for (let i = 0; i < 3; i += 1) {
      this.workers.push({ busy: false, host: null, iframe: null, slot: null });
    }

    document.addEventListener("visibilitychange", this.onVisible);
  }

  /** Photograph one artboard. The caller owns the picture: close it, or
   * hand it to exactly one card. Artboard faults reject as ArtboardShotError;
   * frame trouble is retried inside, never surfaced. */
  shoot(job: FrameLoad, scale: number): Promise<ImageBitmap> {
    const { promise, reject, resolve } = Promise.withResolvers<ImageBitmap>();

    this.pending.push({ job, notBefore: 0, reject, resolve, scale, silent: 0 });
    this.pump();

    return promise;
  }

  /** Free workers minus shots ready to run: how many more the studio may send. */
  spare(): number {
    const now = performance.now();

    return (
      this.workers.filter((worker) => !worker.busy).length -
      this.pending.filter((entry) => entry.notBefore <= now).length
    );
  }

  private onVisible = (): void => {
    if (!document.hidden) {
      this.pump();
    }
  };

  /** Free workers take the earliest-enqueued shot whose retry delay passed. */
  private pump(): void {
    if (this.closed || document.hidden) {
      return;
    }

    const now = performance.now();

    for (const worker of this.workers) {
      if (worker.busy) {
        continue;
      }

      const at = this.pending.findIndex((entry) => entry.notBefore <= now);

      if (at === -1) {
        return;
      }

      const [next] = this.pending.splice(at, 1);

      if (!next) {
        return;
      }

      void this.run(worker, next);
    }
  }

  /**
   * A fresh pool hostname means a fresh renderer process for the next
   * shot. The old name quarantines instead of abandoning: a wedged process
   * may still own it, so it returns to service only under pool pressure.
   */
  private static recycle(worker: Worker): void {
    worker.host?.dispose();
    worker.host = null;
    worker.iframe?.remove();
    worker.iframe = null;

    if (worker.slot !== null) {
      releaseFrameId(worker.slot, true);
      worker.slot = null;
    }
  }

  private ensure(worker: Worker): FrameHost {
    if (worker.host && worker.iframe?.isConnected) {
      return worker.host;
    }

    SnapshotQueue.recycle(worker);
    const slot = acquireFrameId();
    const iframe = document.createElement("iframe");
    iframe.setAttribute("sandbox", "allow-scripts");
    iframe.setAttribute("csp", FRAME_CSP);
    iframe.setAttribute("aria-hidden", "true");
    iframe.tabIndex = -1;
    iframe.src = frameUrl(slot);
    worker.slot = slot;
    document.body.prepend(iframe);
    worker.iframe = iframe;

    const host = new FrameHost(iframe, {
      flood: "recover",
      // Unreachable with pings off and recover on, but a dead frame must
      // never stay in the pool, so it recycles like any other silence.
      onDead: () => {
        if (worker.host === host) {
          SnapshotQueue.recycle(worker);
          this.pump();
        }
      },
      // Pool shots await their own want promise, which carries the
      // failure; nothing extra surfaces here.
      onFailed: silent,
      watch: false,
    });

    worker.host = host;

    return host;
  }

  private async run(worker: Worker, entry: Pending): Promise<void> {
    worker.busy = true;

    try {
      if (document.hidden) {
        // The attempt is not consumed; the pump reruns on visibilitychange.
        this.pending.push(entry);

        return;
      }

      const host = this.ensure(worker);
      const { height, width } = entry.job.artboard;

      // The frame must really be painted, or its pictures wait a second each
      // or come out blank: not covered, not transparent, not off-screen. On
      // top of everything at 0.2% opacity nobody sees it, and it ignores input.
      if (worker.iframe) {
        worker.iframe.style.cssText =
          "position:fixed;left:0;top:0;opacity:0.002;pointer-events:none;z-index:2147483647;" +
          `width:${String(width)}px;height:${String(height)}px;border:0;`;
      }

      entry.resolve(await SnapshotQueue.attempt(host, entry));
    } catch (error) {
      await this.settle(worker, entry, error instanceof Error ? error : new Error(String(error)));
    } finally {
      worker.busy = false;
      this.pump();
      // Pool completions are the only signal that a frame freed up, so the
      // studio picks the next board now instead of stalling on slow shots.
      this.onFree();
    }
  }

  /** Load, freeze and photograph on one frame. Never overlaps another
   * snapshot on the same frame: the worker stays busy until this settles. */
  private static async attempt(host: FrameHost, entry: Pending): Promise<ImageBitmap> {
    let frameError: string | null = null;

    const off = host.subscribe((message) => {
      if (message.kind === "frame-error" && frameError === null) {
        frameError = message.message;
      }
    });

    try {
      const shot = (async (): Promise<ImageBitmap> => {
        try {
          await host.want({ ...entry.job, time: entry.job.time });

          // Freeze the clocks so the shot is deterministic, and idle frames
          // burn no CPU while they wait for the next board.
          host.freeze();

          const width = Math.max(1, Math.round(entry.job.artboard.width * entry.scale));

          const height = Math.max(1, Math.round(entry.job.artboard.height * entry.scale));

          const answer = await host.snapshot(entry.scale, width, height);

          return answer.bitmap;
        } catch (error) {
          if (frameError !== null) {
            throw new ArtboardShotError(frameError);
          }

          throw error;
        }
      })();

      const gate = Promise.withResolvers<never>();

      const timer = window.setTimeout(
        () => gate.reject(new Error("picture frame too slow")),
        SHOT_TIMEOUT_MS,
      );

      try {
        return await Promise.race([shot, gate.promise]);
      } finally {
        window.clearTimeout(timer);
      }
    } finally {
      off();
    }
  }

  /** Attribute one failed attempt: retry later, or blame the artboard. Only
   * a booted frame that answers nothing, not even a ping, counts as silent;
   * two silent fresh frames fault the artboard. A frame that never booted
   * recycles without counting: no project code ran yet, so the pool failed.
   * Slowness alone never earns an error card. */
  private async settle(worker: Worker, entry: Pending, error: Error): Promise<void> {
    if (this.closed) {
      entry.reject(new Error("picture pool closed"));

      return;
    }

    if (error instanceof ArtboardShotError) {
      entry.reject(error);

      return;
    }

    if (document.hidden) {
      // Paused, not failed: the attempt is not consumed.
      this.pending.push(entry);

      return;
    }

    const { message } = error;
    const { host } = worker;

    const living = host !== null && (await host.alive(PING_TIMEOUT_MS).catch(() => false));

    if (this.closed) {
      entry.reject(new Error("picture pool closed"));

      return;
    }

    // Its late answer must never meet the next artboard's request.
    const booted = host !== null && host.isReady();
    SnapshotQueue.recycle(worker);

    if (living) {
      this.requeue(entry, entry.silent);

      return;
    }

    // A flood recovery already rebooted the host under us: the artboard
    // breaks every frame it lands in, so it counts like silence.
    if (message === "frame flooded, rebooted" || booted) {
      const silentCount = entry.silent + 1;

      if (silentCount >= MAX_SILENT_FRAMES) {
        entry.reject(
          new ArtboardShotError(
            message === "frame flooded, rebooted"
              ? "This artboard kept flooding Studio with messages. Check it for a loop that posts them."
              : "This artboard stopped answering while it was pictured. Check it for an endless loop.",
          ),
        );

        return;
      }

      this.requeue(entry, silentCount);

      return;
    }

    this.requeue(entry, entry.silent);
  }

  /** Someone else goes first; this artboard retries after a fixed pause. */
  private requeue(entry: Pending, silentCount: number): void {
    this.pending.push({
      ...entry,
      notBefore: performance.now() + RETRY_DELAY_MS,
      silent: silentCount,
    });
    // The retry's pause outlives every in-flight shot: wake the pool for
    // it, since no completion may come to repump.
    window.setTimeout(() => this.pump(), RETRY_DELAY_MS + 50);
    this.pump();
  }

  /** Forget an artboard's failures so Reload photographs it again. */
  forget(id: string): void {
    for (const entry of this.pending) {
      if (entry.job.artboard.id === id) {
        this.pending[this.pending.indexOf(entry)] = {
          ...entry,
          notBefore: 0,
          silent: 0,
        };
      }
    }

    this.pump();
  }

  dispose(): void {
    this.closed = true;
    document.removeEventListener("visibilitychange", this.onVisible);

    for (const worker of this.workers) {
      worker.host?.dispose();
      worker.iframe?.remove();
      worker.host = null;
      worker.iframe = null;
    }

    for (const entry of this.pending.splice(0)) {
      entry.reject(new Error("picture pool closed"));
    }
  }
}
