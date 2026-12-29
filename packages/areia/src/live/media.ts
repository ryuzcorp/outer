/**
 * Pictures and sounds in a project. The live document holds text only, so a
 * media file's text is one line that names its bytes by their SHA-256; the
 * bytes themselves live beside the document, private to the project. The
 * name carries the hash's first 8 hex digits: another picture is always
 * another path, the same picture is the same path with the same line, and
 * two people can never upload one name for different bytes.
 */

/** The types a project may hold, by file extension. */
const TYPES = new Map(
  Object.entries({
    avif: "image/avif",
    gif: "image/gif",
    jpeg: "image/jpeg",
    jpg: "image/jpeg",
    m4a: "audio/mp4",
    mp3: "audio/mpeg",
    ogg: "audio/ogg",
    png: "image/png",
    wav: "audio/wav",
    webp: "image/webp",
  } as const),
);

export type MediaType = typeof TYPES extends Map<string, infer Type> ? Type : never;

/** What a media file's line says about its bytes. */
export interface MediaRef {
  /** SHA-256 of the bytes, 64 lowercase hex digits. */
  readonly hash: string;
  readonly size: number;
  readonly type: MediaType;
}

/** One media file holds at most this many bytes: Outer publishes no larger file. */
export const MAX_MEDIA_BYTES = 10 * 1024 * 1024;

/** How many leading bytes `sniffMedia` needs. */
export const SNIFF_BYTES = 16;

const LINE =
  /^studio-media sha256=(?<hash>[0-9a-f]{64}) size=(?<size>[1-9][0-9]{0,8}) type=(?<type>[a-z]+\/[a-z0-9]+)\n$/u;

/** The type a path's extension stands for, or null when it names no media file. */
export const mediaTypeOf = (path: string): MediaType | null => {
  const extension = /\.(?<extension>[^./]+)$/u.exec(path)?.groups?.["extension"];

  return TYPES.get(extension?.toLowerCase() ?? "") ?? null;
};

/** The one line a media file holds in the document. */
export const formatMedia = ({ hash, size, type }: MediaRef): string =>
  `studio-media sha256=${hash} size=${String(size)} type=${type}\n`;

/**
 * The media path for bytes: `stem` with `-<first 8 of hash>` before the
 * extension, replacing an 8-hex suffix already there. The editor names
 * every upload this way, so a name always matches its line.
 */
export const mediaPath = (path: string, hash: string): string => {
  const suffix = hash.slice(0, 8);
  const dot = path.lastIndexOf(".");

  if (dot === -1) {
    return `${path}-${suffix}`;
  }

  return `${path.slice(0, dot).replace(/-[0-9a-f]{8}$/u, "")}-${suffix}${path.slice(dot)}`;
};

/** Read a media file's line at `path`, or null when it is not exactly one. */
export const parseMedia = (path: string, text: string): MediaRef | null => {
  const { hash, size, type } = LINE.exec(text)?.groups ?? {};
  const expected = mediaTypeOf(path);

  if (hash === undefined || expected === null || type !== expected) {
    return null;
  }

  // The name carries the hash: a line only stands under its own path.
  const dot = path.lastIndexOf(".");
  const stem = dot === -1 ? path : path.slice(0, dot);

  if (!stem.endsWith(`-${hash.slice(0, 8)}`)) {
    return null;
  }

  const bytes = Number(size);

  return bytes <= MAX_MEDIA_BYTES ? { hash, size: bytes, type: expected } : null;
};

/**
 * How each type begins, one character per byte, `.` for any byte. An MP3
 * starts with an ID3 tag or with a layer III frame; AAC shares its first
 * byte, and an MP4 video the `ftyp`, so both are told apart by what follows.
 */
const SIGNATURES: readonly (readonly [RegExp, MediaType])[] = [
  [/^\u0089PNG\r\n.\n/su, "image/png"],
  [/^\u00FF\u00D8\u00FF/u, "image/jpeg"],
  [/^GIF8[79]a/u, "image/gif"],
  [/^RIFF.{4}WEBP/su, "image/webp"],
  [/^.{4}ftypavi[fs]/su, "image/avif"],
  [/^ID3/u, "audio/mpeg"],
  [/^\u00FF[\u00E2\u00E3\u00F2\u00F3\u00FA\u00FB]/u, "audio/mpeg"],
  [/^.{4}ftypM4A /su, "audio/mp4"],
  [/^OggS/u, "audio/ogg"],
  [/^RIFF.{4}WAVE/su, "audio/wav"],
];

/**
 * The type the bytes themselves show, never the name or what the sender says.
 * Null for everything a project may not hold.
 */
export const sniffMedia = (bytes: Uint8Array): MediaType | null => {
  const start = String.fromCodePoint(...bytes.subarray(0, SNIFF_BYTES));

  return SIGNATURES.find(([signature]) => signature.test(start))?.[1] ?? null;
};

/** The SHA-256 of bytes, as 64 lowercase hex digits. */
export const sha256Hex = async (bytes: Uint8Array): Promise<string> => {
  // A stream chunk may be a view into a pool, so copy to an exact buffer:
  // the digest must hash these bytes and only these.
  const copy = Uint8Array.from(bytes);
  // SAFETY: copied above, so the buffer is never shared or detached.
  const digest = await crypto.subtle.digest("SHA-256", copy.buffer as ArrayBuffer);

  return [...new Uint8Array(digest)].map((byte) => byte.toString(16).padStart(2, "0")).join("");
};
