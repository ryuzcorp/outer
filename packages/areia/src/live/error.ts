/** Every failure the live project raises on purpose. `code` is stable. */
export type LiveErrorCode = "LIVE_MANIFEST" | "LIVE_CHANGE" | "LIVE_PARSE" | "LIVE_GONE";

export class LiveError extends Error {
  readonly code: LiveErrorCode;

  constructor(code: LiveErrorCode, message: string, options?: ErrorOptions) {
    super(message, options);
    this.name = "LiveError";
    this.code = code;
  }
}
