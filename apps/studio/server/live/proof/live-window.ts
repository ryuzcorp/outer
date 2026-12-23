/**
 * The contract between the proof driver (in the page) and the proof
 * harness (in Node). One global shape, every field optional, so neither
 * side asserts about the other: the page assigns what it tracks, the
 * harness reads what is there.
 */

export interface ProofWindowLive {
  readonly acked?: string[];
  readonly arrivals?: {
    readonly at: number;
    readonly bytes: number;
    readonly version: number;
  }[];
  readonly pending?: () => number;
  ready?: boolean;
  readonly received?: () => number;
  readonly recvBytes?: () => number;
  readonly sent?: () => number;
  readonly sentBytes?: () => number;
  readonly version?: () => number;
  readonly view?: () => [string, string][];
}

export interface ProofWindowKey {
  readonly caret: () => number;
  readonly stop: () => void;
  readonly type: (ch: string) => void;
  readonly typed: () => string[];
}

declare global {
  interface Window {
    __live?: ProofWindowLive;
    __key?: ProofWindowKey;
    __stop?: () => void;
  }
}
