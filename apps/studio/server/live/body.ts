/**
 * Read a JSON request body with a byte cap, before parsing. The
 * `Content-Length` header is checked first, then the stream itself is read
 * in chunks so a lying or missing header cannot smuggle an unbounded body
 * into `JSON.parse`. Every studio route reads through here.
 */
import { decodeJsonValue } from "areia/live";
import type { JsonValue } from "areia/live";

/** How far a studio request body may go: 413 past, 400 when it is not JSON. */
export class BodyError extends Error {
  readonly status: number;

  constructor(status: number, message: string) {
    super(message);
    this.name = "BodyError";
    this.status = status;
  }
}

/**
 * One request body, raw bytes with a byte cap. The `Content-Length`
 * header is checked first, then the stream itself is read in chunks, so
 * a lying or missing header cannot smuggle an unbounded body past the
 * cap. Empty when there is none. Past the cap throws 413.
 */
export const readBodyBytes = async (req: Request, maxBytes: number): Promise<Uint8Array> => {
  const declared = Number(req.headers.get("content-length") ?? "0");

  if (declared > maxBytes) {
    throw new BodyError(413, "the body is too large");
  }

  if (req.body === null) {
    return new Uint8Array(0);
  }

  const reader = req.body.getReader();
  const chunks: Uint8Array[] = [];
  let seen = 0;

  for (;;) {
    // oxlint-disable-next-line no-await-in-loop -- a body stream reads one chunk at a time.
    const { done, value } = await reader.read();

    if (done) {
      break;
    }

    seen += value.length;

    if (seen > maxBytes) {
      // oxlint-disable-next-line no-await-in-loop -- cancelling ends the sequential read.
      await reader.cancel();

      throw new BodyError(413, "the body is too large");
    }

    chunks.push(value);
  }

  if (chunks.length === 0) {
    return new Uint8Array(0);
  }

  if (chunks.length === 1) {
    return chunks[0] ?? new Uint8Array(0);
  }

  return concat(chunks, seen);
};

/** Parse `req`'s JSON body: only `application/json` (415 otherwise), refusing bodies past `maxBytes`. */
export const readJsonBody = async (req: Request, maxBytes: number): Promise<JsonValue> => {
  const media = (req.headers.get("content-type") ?? "").split(";")[0]?.trim().toLowerCase();

  if (media !== "application/json") {
    throw new BodyError(415, "the body must be JSON");
  }

  const text = new TextDecoder().decode(await readBodyBytes(req, maxBytes));

  try {
    // `JSON.parse` only produces JSON values; the decode names that.
    return decodeJsonValue(JSON.parse(text));
  } catch {
    throw new BodyError(400, "the body must be JSON");
  }
};

/** Join buffered chunks into one array without growing it twice. */
const concat = (chunks: readonly Uint8Array[], seen: number): Uint8Array => {
  const out = new Uint8Array(seen);
  let at = 0;

  for (const chunk of chunks) {
    out.set(chunk, at);
    at += chunk.length;
  }

  return out;
};
