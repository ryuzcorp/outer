/**
 * The artboard itself failed (it threw while rendering, or the frame
 * reported an error about the project): the picture pool blames the
 * artboard on the first sight and never spends a second frame on it. The
 * message is the artboard's own error, for its own card with Reload.
 */
export class ArtboardShotError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "ArtboardShotError";
  }
}
