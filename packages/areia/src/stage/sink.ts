import {
  AudioBufferSource,
  Mp4OutputFormat,
  Output,
  StreamTarget,
  VideoSample,
  VideoSampleSource,
  canEncodeAudio,
  canEncodeVideo,
} from "mediabunny";

import { AreiaError } from "../runtime/error.ts";
import type { VideoCodec } from "./export.ts";

/** One video track fed canvas by canvas, finalized to MP4. */
export interface VideoSink {
  /** Encode one frame held for `duration` seconds from `timestamp`. */
  readonly add: (frame: CanvasImageSource, timestamp: number, duration: number) => Promise<void>;
  /** Close the tracks and finalize the file. */
  readonly finalize: () => Promise<void>;
  /** Drop the file and free the encoder. */
  readonly cancel: () => Promise<void>;
}

let aacRegistered = false;

/** Native AAC first; the bundled WASM encoder only when it is missing. */
const ensureAac = async (buffer: AudioBuffer): Promise<void> => {
  const config = {
    bitrate: 128_000,
    numberOfChannels: buffer.numberOfChannels,
    sampleRate: buffer.sampleRate,
  };

  if (await canEncodeAudio("aac", config)) {
    return;
  }

  if (!aacRegistered) {
    aacRegistered = true;
    // Dynamic import is the point: the WASM encoder loads only when native AAC is missing.
    const { registerAacEncoder } = await import("@mediabunny/aac-encoder");
    registerAacEncoder();
  }

  if (!(await canEncodeAudio("aac", config))) {
    throw new AreiaError(
      "EXPORT_UNSUPPORTED",
      `AAC audio is not encodable in this browser (${String(buffer.sampleRate)} Hz)`,
    );
  }
};

/**
 * MP4 through WebCodecs, with an AAC track when `audio` is mixed. `write`
 * receives every chunk with its byte position (positions may repeat or go
 * back; the muxer patches headers).
 */
export const createMp4Sink = async (options: {
  readonly audio?: AudioBuffer;
  readonly bitrate: number;
  readonly codec: VideoCodec;
  readonly frameRate: number;
  readonly height: number;
  readonly width: number;
  readonly write: (chunk: Uint8Array, position: number) => void | Promise<void>;
}): Promise<VideoSink> => {
  const { audio, bitrate, codec, frameRate, height, width, write } = options;

  if (!(await canEncodeVideo(codec, { bitrate, frameRate, height, width }))) {
    throw new AreiaError(
      "EXPORT_UNSUPPORTED",
      `codec "${codec}" is not encodable at ${String(width)}x${String(height)}@${String(frameRate)}fps`,
    );
  }

  if (audio !== undefined) {
    await ensureAac(audio);
  }

  const writable = new WritableStream({
    write: (chunk: { data: Uint8Array; position: number }) => write(chunk.data, chunk.position),
  });

  const output = new Output({
    format: new Mp4OutputFormat(),
    target: new StreamTarget(writable),
  });

  const source = new VideoSampleSource({ bitrate, codec });
  output.addVideoTrack(source, { frameRate });

  const audioSource =
    audio === undefined ? undefined : new AudioBufferSource({ bitrate: 128_000, codec: "aac" });

  if (audioSource !== undefined) {
    output.addAudioTrack(audioSource);
  }

  await output.start();

  return {
    add: async (frame: CanvasImageSource, timestamp: number, duration: number): Promise<void> => {
      const sample = new VideoSample(frame, { duration, timestamp });

      try {
        await source.add(sample);
      } finally {
        sample.close();
      }
    },
    cancel: (): Promise<void> => output.cancel(),
    finalize: (): Promise<void> => {
      source.close();

      if (audio !== undefined && audioSource !== undefined) {
        return audioSource.add(audio).then(() => {
          audioSource.close();

          return output.finalize();
        });
      }

      return output.finalize();
    },
  };
};
