/**
 * What fits on this screen: whether it edits at all, and which side panels it
 * shows. A screen with room for one panel puts the layers list in place of
 * Properties.
 */

import { atom, watch } from "ilha";
import type { AtomHandle } from "ilha";

/** Below this a screen only pans, zooms and plays. */
const VIEW_ONLY = "(width < 700px), (pointer: coarse) and (width <= 1100px)";

/** Below this the two side panels and the canvas tools do not fit side by side. */
const ONE_PANEL = "(width < 960px)";

/** The layers list stays closed once someone closed it. */
const LAYERS_KEY = "studio.layers";

const storedLayers = (): boolean => {
  try {
    return window.localStorage.getItem(LAYERS_KEY) !== "closed";
  } catch {
    return true;
  }
};

export interface Screen {
  readonly viewOnly: AtomHandle<boolean>;
  /** Which of the editing panels are on screen now. */
  readonly panels: () => { readonly layers: boolean; readonly properties: boolean };
  readonly openLayers: (open: boolean) => void;
}

export const useScreen = (): Screen => {
  const viewOnly = atom(window.matchMedia(VIEW_ONLY).matches);
  const onePanel = atom(window.matchMedia(ONE_PANEL).matches);
  // With room for one panel, Properties comes first.
  const layersOpen = atom(window.matchMedia(ONE_PANEL).matches ? false : storedLayers());

  watch.once(({ signal }) => {
    const small = window.matchMedia(VIEW_ONLY);
    const narrow = window.matchMedia(ONE_PANEL);

    small.addEventListener("change", () => viewOnly.set(small.matches), { signal });
    narrow.addEventListener(
      "change",
      () => {
        onePanel.set(narrow.matches);
        layersOpen.set(narrow.matches ? false : storedLayers());
      },
      { signal },
    );
  });

  return {
    openLayers: (open) => {
      layersOpen.set(open);

      // Only a screen with room for both says how the person likes it.
      if (onePanel()) {
        return;
      }

      try {
        window.localStorage.setItem(LAYERS_KEY, open ? "open" : "closed");
      } catch {
        // A private window forgets the choice; the atom still holds it.
      }
    },
    panels: () => {
      const editing = !viewOnly();
      const layers = editing && layersOpen();

      return { layers, properties: editing && !(layers && onePanel()) };
    },
    viewOnly,
  };
};
