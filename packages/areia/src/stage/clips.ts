/**
 * Clips nest, and times inside them are local: an element's local time is the
 * composition time minus the starts of the clips enclosing it (never the
 * element's own start when it is a clip wrapper).
 */

interface Span {
  readonly duration: number | undefined;
  readonly start: number;
}

const numberAttribute = (element: Element, name: string): number | undefined => {
  const raw = element.getAttribute(name);

  if (raw === null) {
    return undefined;
  }

  const value = Number(raw);

  return Number.isFinite(value) ? value : undefined;
};

/** Enclosing clips, innermost first. */
const spans = (element: Element): Span[] => {
  const found: Span[] = [];
  let parent = element.parentElement;

  while (parent !== null) {
    if (Object.hasOwn(parent.dataset, "areiaClip")) {
      found.push({
        duration: numberAttribute(parent, "data-areia-clip-duration"),
        start: numberAttribute(parent, "data-areia-clip-start") ?? 0,
      });
    }

    parent = parent.parentElement;
  }

  return found;
};

/** Sum of the starts of the clips enclosing `element`. */
export const clipOffset = (element: Element): number => {
  let offset = 0;

  for (const span of spans(element)) {
    offset += span.start;
  }

  return offset;
};

/**
 * Absolute end of a window with local `start`/`duration` under `element`'s
 * clips: shifted out through every enclosing clip, cut at the earliest
 * enclosing end. `undefined` means open-ended.
 */
export const clipEnd = (
  element: Element,
  start: number,
  duration: number | undefined,
): number | undefined => {
  const chain = spans(element);
  let end = duration === undefined ? undefined : start + duration;

  for (const span of chain) {
    if (end !== undefined) {
      end += span.start;
    }
  }

  let origin = 0;

  for (const span of chain.toReversed()) {
    if (span.duration !== undefined) {
      const cutoff = origin + span.start + span.duration;
      end = end === undefined ? cutoff : Math.min(end, cutoff);
    }

    origin += span.start;
  }

  return end;
};

export const clipNumber = numberAttribute;
