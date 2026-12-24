/**
 * Frames in, MP4 out. The caller draws the frames elsewhere (a sandboxed
 * frame), so this side never touches project code.
 */

import { frameCount, frameTime } from "../runtime/composition.ts";
import { AreiaError } from "../runtime/error.ts";
import type { AudioTrack } from "./audio.ts";
import { createMp4Sink } from "./sink.ts";

export interface VideoFrames {
  /** Even, in pixels: H.264 cannot hold an odd side. */
  readonly width: number;
  readonly height: number;
  readonly frameRate: number;
  /** Milliseconds. */
  readonly duration: number;
  /** Target video bitrate in bits per second. */
  readonly bitrate: number;
  readonly tracks: readonly AudioTrack[];
  /** The bytes of one track's source; the caller decides what it may read. */
  readonly sound: (src: string) => ArrayBuffer | Promise<ArrayBuffer>;
  /** The picture at `ms`. A pixel larger than the video is cut off. */
  readonly draw: (ms: number) => Promise<ImageBitmap>;
  readonly onFrame?: (done: number, total: number) => void;
  readonly signal?: AbortSignal;
}

const checkAborted = (signal: AbortSignal | undefined): void => {
  if (signal?.aborted === true) {
    throw new AreiaError("EXPORT_ABORTED", "export aborted");
  }
};

/** Most memory one video's sounds may take once decoded, the mix included. */
const MAX_AUDIO_BYTES = 256 * 1024 * 1024;

/** A decoded sample is a 32-bit float in every channel. */
const holdAudio = (held: number, samples: number, channels: number): number => {
  const bytes = held + samples * channels * Float32Array.BYTES_PER_ELEMENT;

  if (bytes > MAX_AUDIO_BYTES) {
    throw new AreiaError(
      "VALUE_INVALID",
      "the sounds in this video need more than 256 MB of memory; use fewer or shorter ones",
    );
  }

  return bytes;
};

/**
 * Decode and mix tracks into one buffer of exactly `duration` ms with volume
 * and fades applied. `undefined` durations play to the end.
 */
const mixAudio = async ({
  duration,
  signal,
  sound,
  tracks,
}: Pick<VideoFrames, "duration" | "signal" | "sound" | "tracks">): Promise<AudioBuffer> => {
  const rate = 48_000;
  const total = Math.max(1, Math.round((duration * rate) / 1000));

  const active = tracks.filter(
    (track) => track.start < duration && (track.duration ?? Infinity) > 0,
  );

  let held = holdAudio(0, total, 2);
  const offline = new OfflineAudioContext(2, total, rate);
  const decoded = new Map<string, AudioBuffer>();

  // One at a time, so sounds past the budget are never all in memory at once.
  /* oxlint-disable eslint/no-await-in-loop */
  for (const src of new Set(active.map((track) => track.src))) {
    const bytes = await sound(src);
    checkAborted(signal);
    let buffer: AudioBuffer;

    try {
      buffer = await offline.decodeAudioData(bytes);
    } catch (error) {
      throw new AreiaError("RENDER_FAILED", "a sound in this video could not be read", {
        cause: error,
      });
    }

    held = holdAudio(held, buffer.length, buffer.numberOfChannels);
    decoded.set(src, buffer);
  }
  /* oxlint-enable eslint/no-await-in-loop */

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

/**
 * Render every frame to MP4 through WebCodecs, with an AAC audio track when
 * there is sound. The file is buffered in memory.
 */
export const encodeVideo = async (options: VideoFrames): Promise<Blob> => {
  const { bitrate, draw, duration, frameRate, height, onFrame, signal, tracks, width } = options;

  if (globalThis.VideoEncoder === undefined) {
    throw new AreiaError("EXPORT_UNSUPPORTED", "this browser cannot make videos");
  }

  checkAborted(signal);
  const audio = tracks.length === 0 ? undefined : await mixAudio(options);
  const chunks: { readonly data: Uint8Array; readonly position: number }[] = [];

  const sink = await createMp4Sink({
    audio,
    bitrate,
    frameRate,
    height,
    width,
    write: (data, position) => {
      chunks.push({ data, position });
    },
  });

  /** Cuts an odd last row or column off a picture larger than the video. */
  let cut: OffscreenCanvasRenderingContext2D | null = null;

  const fit = (bitmap: ImageBitmap): CanvasImageSource => {
    if (bitmap.width === width && bitmap.height === height) {
      return bitmap;
    }

    cut ??= new OffscreenCanvas(width, height).getContext("2d");

    if (cut === null) {
      throw new AreiaError("EXPORT_UNSUPPORTED", "this browser cannot make videos");
    }

    cut.drawImage(bitmap, 0, 0);

    return cut.canvas;
  };

  const total = frameCount({ duration, frameRate });

  // The next frame is drawn while this one encodes, so one is always on the
  // way; its failure is heard when the loop awaits it.
  const request = (frame: number): Promise<ImageBitmap> => {
    const drawn = draw(frameTime({ frameRate }, frame));
    drawn.catch(() => null);

    return drawn;
  };

  let next = request(0);

  try {
    for (let frame = 0; frame < total; frame += 1) {
      checkAborted(signal);
      // oxlint-disable-next-line eslint/no-await-in-loop -- frames encode in order.
      const bitmap = await next;

      try {
        checkAborted(signal);

        if (frame + 1 < total) {
          next = request(frame + 1);
        }

        // oxlint-disable-next-line eslint/no-await-in-loop -- encoder backpressure.
        await sink.add(fit(bitmap), frame / frameRate, 1 / frameRate);
      } finally {
        bitmap.close();
      }

      onFrame?.(frame + 1, total);
    }

    await sink.finalize();
  } catch (error) {
    // Closing a picture already closed does nothing.
    void next.then(
      (bitmap) => bitmap.close(),
      () => null,
    );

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
};
