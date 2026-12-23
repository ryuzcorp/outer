import type { Composition } from "../runtime/composition.ts";
import { frameCount, frameTime } from "../runtime/composition.ts";
import { AreiaError } from "../runtime/error.ts";
import type { AudioTrack } from "./audio.ts";
import { readAudio } from "./audio.ts";
import { createMp4Sink } from "./sink.ts";
import { openStage } from "./stage.ts";

export type VideoCodec = "avc" | "vp9" | "av1";

export interface ExportVideoOptions {
  readonly composition: Composition;
  readonly codec: VideoCodec;
  /** Target video bitrate in bits per second. */
  readonly bitrate: number;
  readonly onFrame?: (done: number, total: number) => void;
  readonly signal?: AbortSignal;
}

const aborted = (): AreiaError => new AreiaError("EXPORT_ABORTED", "export aborted");

const checkAborted = (signal: AbortSignal | undefined): void => {
  if (signal?.aborted === true) {
    throw aborted();
  }
};

/**
 * Fetch, decode and mix tracks into one buffer of exactly `duration` ms with
 * volume and fades applied. `undefined` durations play to the end.
 */
const mixAudio = async (options: {
  readonly duration: number;
  readonly tracks: readonly AudioTrack[];
  readonly signal?: AbortSignal;
}): Promise<AudioBuffer> => {
  const { duration, signal, tracks } = options;

  if (globalThis.OfflineAudioContext === undefined) {
    throw new AreiaError(
      "EXPORT_UNSUPPORTED",
      "audio mixing needs OfflineAudioContext, which is unavailable in this browser",
    );
  }

  checkAborted(signal);
  const rate = 48_000;
  const total = Math.max(1, Math.round((duration * rate) / 1000));

  const active = tracks.filter(
    (track) => track.start < duration && (track.duration ?? Infinity) > 0,
  );

  const offline = new OfflineAudioContext(2, total, rate);

  if (active.length === 0) {
    return offline.startRendering();
  }

  const sources = [...new Set(active.map((track) => track.src))];

  const decoded = new Map<string, AudioBuffer>(
    await Promise.all(
      sources.map(async (src): Promise<[string, AudioBuffer]> => {
        checkAborted(signal);

        try {
          const response = await fetch(src, { signal });

          if (!response.ok) {
            throw new Error(`HTTP ${String(response.status)}`);
          }

          try {
            return [src, await offline.decodeAudioData(await response.arrayBuffer())];
          } catch (error) {
            const detail = error instanceof Error ? error.message : String(error);

            throw new AreiaError("RENDER_FAILED", `cannot decode audio "${src}": ${detail}`);
          }
        } catch (error) {
          checkAborted(signal);

          if (error instanceof AreiaError) {
            throw error;
          }

          const detail = error instanceof Error ? error.message : String(error);
          throw new AreiaError("RENDER_FAILED", `cannot fetch audio "${src}": ${detail}`);
        }
      }),
    ),
  );

  for (const track of active) {
    // SAFETY: every active src was decoded in the loop above.
    const buffer = decoded.get(track.src) as AudioBuffer;
    const when = track.start / 1000;
    const lengthMs = track.duration ?? duration - track.start;

    const play = Math.min(lengthMs / 1000, Math.max(0, buffer.duration - track.offset / 1000));

    if (play <= 0) {
      continue;
    }

    const playMs = play * 1000;

    const level = (at: number): number => {
      let factor = 1;

      if (track.fadeIn > 0 && at < track.fadeIn) {
        factor = Math.min(factor, Math.max(0, at / track.fadeIn));
      }

      if (track.fadeOut > 0 && lengthMs - at < track.fadeOut) {
        factor = Math.min(factor, Math.max(0, (lengthMs - at) / track.fadeOut));
      }

      return track.volume * factor;
    };

    const outStart = lengthMs - track.fadeOut;
    const source = offline.createBufferSource();
    source.buffer = buffer;
    const gain = offline.createGain();
    gain.gain.setValueAtTime(level(0), when);

    if (track.fadeIn > 0 && track.fadeIn < playMs) {
      gain.gain.linearRampToValueAtTime(level(track.fadeIn), when + track.fadeIn / 1000);
    }

    if (track.fadeOut > 0 && outStart > 0 && outStart < playMs) {
      gain.gain.linearRampToValueAtTime(level(outStart), when + outStart / 1000);
    }

    gain.gain.linearRampToValueAtTime(level(playMs), when + play);
    source.connect(gain);
    gain.connect(offline.destination);
    source.start(when, track.offset / 1000, play);
  }

  checkAborted(signal);

  return offline.startRendering();
};

/** Render one frame and return it as a PNG blob. */
export const exportStill = async (options: {
  readonly at: number;
  readonly composition: Composition;
}): Promise<Blob> => {
  const { at, composition } = options;
  const stage = await openStage(composition);

  try {
    const canvas = await stage.draw(at);

    const { promise, reject, resolve } = Promise.withResolvers<Blob>();
    canvas.toBlob((result) => {
      if (result === null) {
        reject(new AreiaError("RENDER_FAILED", `failed encoding PNG at ${String(at)}ms`));
      } else {
        resolve(result);
      }
    }, "image/png");

    return promise;
  } finally {
    stage.dispose();
  }
};

/**
 * Render every frame to MP4 through WebCodecs, with an AAC audio track when
 * the composition has any. The file is buffered in memory.
 */
export const exportVideo = async (options: ExportVideoOptions): Promise<Blob> => {
  const { bitrate, codec, composition, onFrame, signal } = options;

  if (globalThis.VideoEncoder === undefined) {
    throw new AreiaError(
      "EXPORT_UNSUPPORTED",
      "video export needs HTTPS or localhost (WebCodecs is unavailable on insecure pages)",
    );
  }

  checkAborted(signal);
  const stage = await openStage(composition);

  try {
    const tracks: readonly AudioTrack[] = readAudio(stage.root);

    const mixed =
      tracks.length === 0
        ? undefined
        : await mixAudio({ duration: composition.duration, signal, tracks });

    const chunks: { readonly data: Uint8Array; readonly position: number }[] = [];

    const sink = await createMp4Sink({
      audio: mixed,
      bitrate,
      codec,
      frameRate: composition.frameRate,
      height: composition.height,
      width: composition.width,
      write: (data, position) => {
        chunks.push({ data, position });
      },
    });

    try {
      const total = frameCount(composition);

      for (let frame = 0; frame < total; frame += 1) {
        checkAborted(signal);
        // oxlint-disable-next-line eslint/no-await-in-loop -- frames must encode in order under encoder backpressure.
        const canvas = await stage.draw(frameTime(composition, frame));
        checkAborted(signal);
        // oxlint-disable-next-line eslint/no-await-in-loop -- frames must encode in order under encoder backpressure.
        await sink.add(canvas, frame / composition.frameRate, 1 / composition.frameRate);
        onFrame?.(frame + 1, total);
      }

      await sink.finalize();
    } catch (error) {
      try {
        await sink.cancel();
      } catch {
        // Keep the original error; a broken sink must not mask it.
      }

      throw error;
    }

    let size = 0;

    for (const chunk of chunks) {
      size = Math.max(size, chunk.position + chunk.data.length);
    }

    const file = new Uint8Array(size);

    for (const chunk of chunks) {
      file.set(chunk.data, chunk.position);
    }

    return new Blob([file], { type: "video/mp4" });
  } finally {
    stage.dispose();
  }
};
