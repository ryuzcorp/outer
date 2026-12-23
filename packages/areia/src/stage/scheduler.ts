/**
 * Which artboards run live and which rest as snapshots.
 *
 * Only artboards in use run: the selected one, the hovered one, ones being
 * edited, plus a small budget of recently used ones. The rest show a bitmap
 * (or a frozen frame) and cost no script time. Pure, so the canvas and the
 * tests share it.
 */

export interface RunState {
  /** Artboard the user selected, if any. */
  readonly selected: string | null;
  /** Artboard under the pointer, if any. */
  readonly hovered: string | null;
  /** Artboards with an edit in flight, by id. */
  readonly editing: ReadonlySet<string>;
  /** Most recently used first; the canvas maintains it. */
  readonly recent: readonly string[];
  /** Live frames besides selected/hovered/editing. */
  readonly budget: number;
}

/** Ids that must hold a live frame, most important first. */
export const liveIds = (state: RunState): readonly string[] => {
  const ids: string[] = [];
  const seen = new Set<string>();

  const take = (id: string | null | undefined): void => {
    if (id !== null && id !== undefined && !seen.has(id)) {
      seen.add(id);
      ids.push(id);
    }
  };

  take(state.selected);
  take(state.hovered);

  for (const id of state.editing) {
    take(id);
  }

  let spare = state.budget;

  for (const id of state.recent) {
    if (spare <= 0) {
      break;
    }

    if (!seen.has(id)) {
      seen.add(id);
      ids.push(id);
      spare -= 1;
    }
  }

  return ids;
};

/** True when `id` keeps a live frame under `state`. */
export const isLive = (state: RunState, id: string): boolean => liveIds(state).includes(id);
