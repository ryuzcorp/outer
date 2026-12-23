/**
 * Control flow for artboard load attempts: a silent frame chains into a
 * retry, an attempt a retry superseded exits quietly. Told apart from
 * project failures by `instanceof` and from each other by `kind`.
 */
export class AttemptError extends Error {
  readonly kind: "hang" | "stale";

  constructor(kind: "hang" | "stale", message: string) {
    super(message);
    this.kind = kind;
    this.name = "AttemptError";
  }
}
