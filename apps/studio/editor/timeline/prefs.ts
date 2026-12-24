/** The timeline's shape is remembered in this browser. */

export interface Prefs {
  readonly open: boolean;
  readonly height: number;
  readonly loop: boolean;
}

const KEY = "studio.timeline";
const DEFAULTS: Prefs = { height: 270, loop: true, open: true };

export const readPrefs = (): Prefs => {
  try {
    const stored: unknown = JSON.parse(window.localStorage.getItem(KEY) ?? "{}");

    if (stored instanceof Object) {
      return {
        height:
          "height" in stored && Number.isFinite(stored.height)
            ? Number(stored.height)
            : DEFAULTS.height,
        loop: !("loop" in stored) || stored.loop !== false,
        open: !("open" in stored) || stored.open !== false,
      };
    }
  } catch {
    // A private window or a damaged entry.
  }

  return DEFAULTS;
};

export const savePrefs = (prefs: Prefs): void => {
  try {
    window.localStorage.setItem(KEY, JSON.stringify(prefs));
  } catch {
    // A private window forgets the choice.
  }
};
