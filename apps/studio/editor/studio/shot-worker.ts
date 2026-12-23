/**
 * The screenshot encoder: one canvas composite in, PNG bytes out. It runs
 * off the main thread, because `canvas.toBlob` is idle-scheduled in Chrome
 * and must not block the canvas. The studio transfers each composite here
 * exactly once per MCP request; the worker holds no state between calls.
 */

interface ShotScope {
  onmessage: ((event: MessageEvent<{ picture: ImageBitmap }>) => void) | null;
  postMessage: (message: { bytes: ArrayBuffer }, transfer: Transferable[]) => void;
}

// SAFETY: this module only ever runs as a dedicated worker; `self` is its scope.
// eslint-disable-next-line anti-slop/no-chained-type-assertions -- DOM types `self` as a window; the worker scope carries the two functions below.
/* oxlint-disable-next-line anti-slop/no-chained-type-assertions -- DOM types `self` as a window; the worker scope carries the two functions below. */
const scope = self as unknown as ShotScope;

// eslint-disable-next-line unicorn/prefer-add-event-listener -- a dedicated worker has exactly one message handler; nothing else registers.
/* oxlint-disable-next-line unicorn/prefer-add-event-listener -- a dedicated worker has exactly one message handler; nothing else registers. */
scope.onmessage = (event: MessageEvent<{ picture: ImageBitmap }>): void => {
  const { picture } = event.data;
  const canvas = new OffscreenCanvas(picture.width, picture.height);
  canvas.getContext("bitmaprenderer")?.transferFromImageBitmap(picture);

  void (async () => {
    const blob = await canvas.convertToBlob({ type: "image/png" });
    const bytes = await blob.arrayBuffer();
    scope.postMessage({ bytes }, [bytes]);
  })();
};
