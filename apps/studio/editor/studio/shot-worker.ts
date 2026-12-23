/**
 * The screenshot encoder: one canvas composite in, PNG bytes out. It runs
 * off the main thread, because `canvas.toBlob` is idle-scheduled in Chrome
 * and must not block the canvas. The studio transfers each composite here
 * exactly once per MCP request; the worker holds no state between calls.
 */

interface ShotScope {
  onmessage: ((event: MessageEvent<{ maxBytes: number; picture: ImageBitmap }>) => void) | null;
  postMessage: (message: { bytes: ArrayBuffer }, transfer: Transferable[]) => void;
}

// SAFETY: this module only ever runs as a dedicated worker; `self` is its scope.
// eslint-disable-next-line anti-slop/no-chained-type-assertions -- DOM types `self` as a window; the worker scope carries the two functions below.
/* oxlint-disable-next-line anti-slop/no-chained-type-assertions -- DOM types `self` as a window; the worker scope carries the two functions below. */
const scope = self as unknown as ShotScope;

/** The picture as a PNG, smaller and smaller until it fits a message. */
const encode = async (
  picture: ImageBitmap,
  maxBytes: number,
  scale: number,
): Promise<ArrayBuffer> => {
  const width = Math.max(1, Math.round(picture.width * scale));
  const height = Math.max(1, Math.round(picture.height * scale));
  const canvas = new OffscreenCanvas(width, height);
  canvas.getContext("2d")?.drawImage(picture, 0, 0, width, height);
  const blob = await canvas.convertToBlob({ type: "image/png" });

  return blob.size > maxBytes ? encode(picture, maxBytes, scale * 0.7) : blob.arrayBuffer();
};

// eslint-disable-next-line unicorn/prefer-add-event-listener -- a dedicated worker has exactly one message handler; nothing else registers.
/* oxlint-disable-next-line unicorn/prefer-add-event-listener -- a dedicated worker has exactly one message handler; nothing else registers. */
scope.onmessage = (event: MessageEvent<{ maxBytes: number; picture: ImageBitmap }>): void => {
  const { maxBytes, picture } = event.data;

  void encode(picture, maxBytes, 1).then((bytes) => scope.postMessage({ bytes }, [bytes]));
};
