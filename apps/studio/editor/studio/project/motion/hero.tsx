import * as stylex from "@stylexjs/stylex";
import { Clip } from "areia";

const rise = stylex.keyframes({
  from: { opacity: 0, transform: "translateY(120px)" },
  to: { opacity: 1, transform: "translateY(0)" },
});

const drift = stylex.keyframes({
  from: { transform: "translateX(-60px)" },
  to: { transform: "translateX(1060px)" },
});

const styles = stylex.create({
  boat: {
    animationDuration: "6s",
    animationIterationCount: "infinite",
    animationName: drift,
    animationTimingFunction: "linear",
    fontSize: 120,
  },
  line: {
    animationDuration: "1.2s",
    animationFillMode: "both",
    animationName: rise,
  },
  root: {
    backgroundImage: "linear-gradient(180deg, #0f172a, #1e3a8a 70%, #0ea5e9)",
    boxSizing: "border-box",
    color: "#fff",
    display: "flex",
    flexDirection: "column",
    fontFamily: "system-ui, sans-serif",
    height: "100vh",
    justifyContent: "center",
    overflow: "hidden",
    padding: 120,
  },
  title: { fontSize: 110, fontWeight: 800, margin: "16px 0 0" },
});

export default function SeqHero() {
  return (
    <div {...stylex.attrs(styles.root)}>
      <Clip start={0} duration={2500}>
        <div {...stylex.attrs(styles.line)}>The fleet wakes up</div>
      </Clip>
      <Clip start={1200}>
        <p {...stylex.attrs(styles.title)}>Good morning, coast</p>
      </Clip>
      <div {...stylex.attrs(styles.boat)}>⛴</div>
    </div>
  );
}
