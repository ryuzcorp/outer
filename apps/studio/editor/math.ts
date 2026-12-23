const SNAP_MS = 10;

export const snap = (ms: number): number => Math.max(0, Math.round(ms / SNAP_MS) * SNAP_MS);

/** Round tick interval (1, 2 or 5 times a power of ten) for about ten ticks. */
export const tickStep = (span: number): number => {
  const rough = span / 10;
  const power = 10 ** Math.floor(Math.log10(rough));

  return [1, 2, 5].map((n) => n * power).find((step) => step >= rough) ?? 10 * power;
};

/** The frame boundary `count` frames away, first snapping to the grid. */
export const stepFrame = (
  ms: number,
  count: number,
  { duration, frameRate }: { duration: number; frameRate: number },
): number => {
  const position = (ms * frameRate) / 1000;

  // The epsilon absorbs float error, so a time on a boundary counts as on it.
  const frame =
    count > 0 ? Math.floor(position + 1e-6) + count : Math.ceil(position - 1e-6) + count;

  return Math.min(Math.max((frame * 1000) / frameRate, 0), duration);
};
