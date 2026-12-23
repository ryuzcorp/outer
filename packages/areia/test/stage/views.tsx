import * as stylex from "@stylexjs/stylex";
import type { Composition } from "areia";
import { Audio, Clip, composition } from "areia";
import { atom } from "ilha";

const drift = stylex.keyframes({
  from: { transform: "translateX(0px)" },
  to: { transform: "translateX(120px)" },
});

const fade = stylex.keyframes({
  from: { opacity: 0 },
  to: { opacity: 1 },
});

const styles = stylex.create({
  box: {
    animationDuration: "2000ms",
    animationFillMode: "both",
    animationName: drift,
    animationTimingFunction: "linear",
    backgroundColor: "#f2825b",
    height: "40px",
    width: "40px",
  },
  inner: {
    animationDuration: "600ms",
    animationFillMode: "both",
    animationName: fade,
    animationTimingFunction: "linear",
    backgroundColor: "#0f6278",
    height: "24px",
    width: "24px",
  },
  label: {
    animationDelay: "200ms",
    animationDuration: "1000ms",
    animationFillMode: "both",
    animationName: fade,
    color: "#fff",
    fontFamily: "system-ui, sans-serif",
    fontSize: "16px",
  },
  stage: {
    backgroundColor: "#112028",
    height: "180px",
    overflow: "hidden",
    position: "relative",
    width: "320px",
  },
});

const NestedView = () => (
  <main {...stylex.attrs(styles.stage)}>
    <Clip start={1000} duration={2000}>
      <div {...stylex.attrs(styles.box)} data-testid="outer-box" />
      <Clip start={500} duration={800}>
        <div {...stylex.attrs(styles.inner)} data-testid="inner-box" />
      </Clip>
      <p {...stylex.attrs(styles.label)} data-testid="label">
        hello
      </p>
    </Clip>
  </main>
);

export const nested = composition({
  duration: 4000,
  frameRate: 30,
  height: 180,
  name: "Nested",
  view: NestedView,
  width: 320,
});

const AudioView = () => (
  <main {...stylex.attrs(styles.stage)}>
    <div {...stylex.attrs(styles.box)} />
    <Audio fadeIn={100} fadeOut={100} duration={1000} src="/tone.wav" start={1000} volume={0.8} />
    <Clip start={500} duration={2500}>
      <Audio duration={400} src="/tone.wav" start={200} />
    </Clip>
  </main>
);

export const song = composition({
  duration: 3000,
  frameRate: 30,
  height: 180,
  name: "Song",
  view: AudioView,
  width: 320,
});

const CounterView = () => {
  const count = atom(0);

  return (
    <main {...stylex.attrs(styles.stage)}>
      <Clip start={1000} duration={2000}>
        <button
          {...stylex.attrs(styles.label)}
          data-testid="btn"
          onclick={() => count.update((n: number) => n + 1)}
          type="button"
        >
          count:{count}
        </button>
      </Clip>
    </main>
  );
};

export const counter = composition({
  duration: 4000,
  frameRate: 30,
  height: 180,
  name: "Counter",
  view: CounterView,
  width: 320,
});

const ManyView = () => (
  <main {...stylex.attrs(styles.stage)}>
    {Array.from({ length: 200 }, (_, index) => (
      <div key={index} {...stylex.attrs(styles.box)} />
    ))}
  </main>
);

export const many = composition({
  duration: 2000,
  frameRate: 30,
  height: 180,
  name: "Many",
  view: ManyView,
  width: 320,
});

const VideoView = () => (
  <main {...stylex.attrs(styles.stage)}>
    <Clip start={500} duration={1500}>
      <video data-testid="vid" src="/clip.mp4" />
    </Clip>
  </main>
);

export const video = composition({
  duration: 2000,
  frameRate: 30,
  height: 180,
  name: "Video",
  view: VideoView,
  width: 320,
});

export const views = { counter, many, nested, song, video };

export type ViewName = keyof typeof views;

// SAFETY: the harness only passes names from this module's own registry.
export const viewOf = (name: string): Composition => views[name as ViewName] ?? nested;
