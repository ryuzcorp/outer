import * as stylex from "@stylexjs/stylex";
import { atom } from "ilha";

const rise = stylex.keyframes({
  from: { opacity: 0, transform: "translateY(48px)" },
  to: { opacity: 1, transform: "none" },
});

const drift = stylex.keyframes({
  from: { transform: "translateX(-6%) scale(1)" },
  to: { transform: "translateX(4%) scale(1.08)" },
});

const draw = stylex.keyframes({
  from: { strokeDashoffset: 900 },
  to: { strokeDashoffset: 0 },
});

const PORTRAIT = "@media (max-aspect-ratio: 1/1)";

const styles = stylex.create({
  cta: {
    animationDelay: "900ms",
    animationDuration: "500ms",
    animationFillMode: "both",
    animationName: rise,
    animationTimingFunction: "cubic-bezier(0.22, 1, 0.36, 1)",
    backgroundColor: { ":hover": "#0b4a5c", default: "#0f6278" },
    borderRadius: 999,
    borderWidth: 0,
    color: "#fff8ec",
    cursor: "pointer",
    fontFamily: "inherit",
    fontSize: "clamp(18px, 2.2vmin, 30px)",
    fontWeight: 600,
    marginTop: "5vmin",
    paddingBlock: "2vmin",
    paddingInline: "4vmin",
    transitionDuration: "150ms",
    transitionProperty: "background-color",
  },
  headline: {
    animationDelay: "200ms",
    animationDuration: "700ms",
    animationFillMode: "both",
    animationName: rise,
    animationTimingFunction: "cubic-bezier(0.22, 1, 0.36, 1)",
    fontSize: { [PORTRAIT]: "13vw", default: "15vmin" },
    fontWeight: 650,
    letterSpacing: "-0.045em",
    lineHeight: 0.98,
    margin: 0,
    maxWidth: "7em",
  },
  island: {
    animationDuration: "3000ms",
    animationFillMode: "both",
    animationName: drift,
    animationTimingFunction: "ease-out",
    bottom: { [PORTRAIT]: 0, default: "-6%" },
    overflow: "visible",
    position: "absolute",
    right: { [PORTRAIT]: "-10%", default: "-4%" },
    width: { [PORTRAIT]: "130%", default: "62%" },
  },
  stage: {
    backgroundColor: "#fbe9cf",
    boxSizing: "border-box",
    color: "#13333d",
    display: "flex",
    flexDirection: "column",
    fontFamily: "system-ui, sans-serif",
    justifyContent: { [PORTRAIT]: "flex-start", default: "center" },
    minHeight: "100vh",
    overflow: "hidden",
    padding: "8vmin",
    position: "relative",
  },
  subline: {
    animationDelay: "500ms",
    animationDuration: "600ms",
    animationFillMode: "both",
    animationName: rise,
    animationTimingFunction: "cubic-bezier(0.22, 1, 0.36, 1)",
    fontSize: { [PORTRAIT]: "4.6vw", default: "3.8vmin" },
    lineHeight: 1.35,
    marginBottom: 0,
    marginTop: "3vmin",
    maxWidth: "24em",
  },
  text: {
    alignItems: "flex-start",
    display: "flex",
    flexDirection: "column",
    position: "relative",
  },
  tide: {
    animationDelay: "600ms",
    animationDuration: "1800ms",
    animationFillMode: "both",
    animationName: draw,
    animationTimingFunction: "ease-in-out",
    strokeDasharray: 900,
  },
});

const Island = () => (
  <svg {...stylex.attrs(styles.island)} aria-hidden="true" fill="none" viewBox="0 0 800 420">
    <circle cx="560" cy="130" fill="#f2825b" r="82" />
    <path d="M60 330C170 320 230 210 370 200C510 190 590 300 740 330Z" fill="#e9b872" />
    <path
      d="M210 288C270 240 310 212 370 206C450 200 510 246 560 284C450 268 330 268 210 288Z"
      fill="#3f7d5c"
    />
    <path d="M-3000 330H3000V600H-3000Z" fill="#0f6278" />
    <path
      {...stylex.attrs(styles.tide)}
      d="M40 372C120 350 180 394 260 372S400 350 480 372S620 394 760 366"
      stroke="#fbe9cf"
      stroke-linecap="round"
      stroke-width="8"
    />
  </svg>
);

export interface HeroProps {
  readonly headline: string;
  readonly subline: string;
}

export const Hero = ({ headline, subline }: HeroProps) => {
  const waves = atom(0);

  return (
    <main {...stylex.attrs(styles.stage)}>
      <Island />
      <div {...stylex.attrs(styles.text)}>
        <h1 {...stylex.attrs(styles.headline)}>{headline}</h1>
        <p {...stylex.attrs(styles.subline)}>{subline}</p>
        <button
          {...stylex.attrs(styles.cta)}
          onclick={() => waves.update((count: number) => count + 1)}
          type="button"
        >
          Waves: {waves}
        </button>
      </div>
    </main>
  );
};
