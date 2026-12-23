import { clipOffset } from "./clips.ts";

/** One paused clock over every CSS animation under a root. */
export interface Clock {
  /** Hold `ms` on every timeline animation. */
  readonly seek: (ms: number) => void;
}

/**
 * Paused clock over `root`: holds finished no-fill animations for backward
 * seeks, and finishes CSSTransitions (UI state, not motion) on sight.
 */
export const createClock = (root: Element): Clock => {
  const held = new Set<CSSAnimation>();

  const collect = (): boolean => {
    let fresh = false;

    for (const animation of root.getAnimations({ subtree: true })) {
      if (animation instanceof CSSAnimation) {
        if (!held.has(animation)) {
          animation.pause();
          held.add(animation);
          fresh = true;
        }
      } else if (animation instanceof CSSTransition) {
        animation.finish();
      }
    }

    return fresh;
  };

  const prune = (): void => {
    for (const animation of held) {
      // SAFETY: KeyframeEffect.target is the animated Element for element and pseudo-element animations.
      const target = (animation.effect as KeyframeEffect | null)?.target;

      if ((target instanceof Element && !target.isConnected) || animation.playState === "idle") {
        // Disconnected, or cancelled by a rerender: setting currentTime would revive the old motion.
        held.delete(animation);
      }
    }
  };

  collect();

  return {
    seek: (ms: number): void => {
      prune();

      // Outermost clips first: seeking a wrapper updates its visibility, and
      // only then do the newly appeared inner animations exist to collect.
      for (let round = 0; round < 16; round += 1) {
        for (const animation of held) {
          // SAFETY: clock animations target elements or their pseudo-elements.
          const target = (animation.effect as KeyframeEffect | null)?.target;

          if (target instanceof Element) {
            animation.currentTime = ms - clipOffset(target);
          }
        }

        // One computed-style read flushes the pending visibility above.
        void getComputedStyle(root).display;

        if (!collect()) {
          break;
        }

        prune();
      }
    },
  };
};
