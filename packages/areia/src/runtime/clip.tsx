import * as stylex from "@stylexjs/stylex";
import { atom, context, createContext, watch } from "ilha";
import type { View } from "ilha";

export interface ClipProps {
  readonly children?: View;
  /** When the children appear, in ms from the start of the enclosing clip. */
  readonly start?: number;
  /** How long they stay, in ms. Without it they stay for good. */
  readonly duration?: number;
  /** Set by the editor's compiler. */
  readonly "data-areia-source"?: string;
}

const hide = stylex.keyframes({
  from: { display: "none" },
  to: { display: "none" },
});

/**
 * The first animation hides the clip until `start`, the second from its end.
 * An element that leaves `display: none` starts its CSS animations from zero,
 * so everything inside is timed from the moment the clip appears, without any
 * script, and clips nest.
 */
const styles = stylex.create({
  clip: {
    animationFillMode: "none, forwards",
    animationName: `${hide}, ${hide}`,
    display: "contents",
  },
});

const EnclosingStart = createContext(0);

/** Firefox ignores `display` in keyframes. Nothing paints in between. */
const canAnimateDisplay = (): boolean => {
  const animation = document.body.animate({ display: ["flex", "flex"] }, 1000);
  const { display } = getComputedStyle(document.body);
  animation.cancel();

  return display === "flex";
};

/** Shows its children for part of the timeline. */
export const Clip = ({ children, duration, start = 0, "data-areia-source": source }: ClipProps) => {
  const from = context(EnclosingStart)() + start;
  const isOpen = atom(true, { snapshot: false });

  watch.once(({ ssr }) => {
    if (ssr || canAnimateDisplay()) {
      return;
    }

    isOpen.set(from === 0);
    const show = setTimeout(() => isOpen.set(true), from);

    const end =
      duration === undefined ? undefined : setTimeout(() => isOpen.set(false), from + duration);

    return () => {
      clearTimeout(show);
      clearTimeout(end);
    };
  });

  const timing = {
    animationDelay: `0ms, ${start + (duration ?? 0)}ms`,
    animationDuration: `${start}ms, ${duration === undefined ? 0 : 1}ms`,
    // Without an end the second animation must not fill, or it would hide.
    animationFillMode: duration === undefined ? "none" : undefined,
    display: isOpen() ? undefined : "none",
  };

  return (
    <div
      {...stylex.attrs(styles.clip)}
      data-areia-clip=""
      data-areia-clip-duration={duration}
      data-areia-clip-start={start}
      data-areia-source={source}
      style={timing}
    >
      <EnclosingStart.Provider value={from}>{children}</EnclosingStart.Provider>
    </div>
  );
};
