export type AreiaErrorCode =
  | "COMPILE_FAILED"
  | "COMPOSITION_INVALID"
  | "EDIT_LOCKED"
  | "EXPORT_ABORTED"
  | "EXPORT_UNSUPPORTED"
  | "RENDER_FAILED"
  | "VALUE_INVALID";

/** Every failure Areia raises on purpose. `code` is stable; `message` is for people. */
export class AreiaError extends Error {
  readonly code: AreiaErrorCode;

  constructor(code: AreiaErrorCode, message: string, options?: ErrorOptions) {
    super(message, options);
    this.name = "AreiaError";
    this.code = code;
  }
}
