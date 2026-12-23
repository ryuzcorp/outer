import * as stylex from "@stylexjs/stylex";
import { Clip } from "areia";

const slide = stylex.keyframes({
  from: { opacity: 0, transform: "translateX(400px)" },
  to: { opacity: 1, transform: "translateX(0)" },
});

const styles = stylex.create({
  card: {
    animationDuration: "1s",
    animationFillMode: "both",
    animationName: slide,
    backgroundColor: "#fff",
    borderRadius: 16,
    color: "#0f172a",
    fontSize: 36,
    fontWeight: 700,
    marginTop: 24,
    padding: "32px 48px",
  },
  root: {
    backgroundImage: "linear-gradient(150deg, #4f46e5, #0ea5e9)",
    boxSizing: "border-box",
    color: "#fff",
    display: "flex",
    flexDirection: "column",
    fontFamily: "system-ui, sans-serif",
    height: "100vh",
    justifyContent: "center",
    padding: 120,
  },
});

export default function SeqCards() {
  return (
    <div {...stylex.attrs(styles.root)}>
      <div style={{ fontSize: 44, fontWeight: 700 }}>Why fleets switch</div>
      <Clip start={400}>
        <div {...stylex.attrs(styles.card)}>Deploys in 41 seconds</div>
      </Clip>
      <Clip start={1400}>
        <div {...stylex.attrs(styles.card)}>Rollbacks in one click</div>
      </Clip>
      <Clip start={2400}>
        <div {...stylex.attrs(styles.card)}>Humans in eleven minutes</div>
      </Clip>
    </div>
  );
}
