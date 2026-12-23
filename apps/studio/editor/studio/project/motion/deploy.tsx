import * as stylex from "@stylexjs/stylex";
import { Clip } from "areia";

const bar = stylex.keyframes({
  from: { transform: "scaleX(0)" },
  to: { transform: "scaleX(1)" },
});

const styles = stylex.create({
  fill: {
    animationDuration: "4s",
    animationFillMode: "forwards",
    animationName: bar,
    animationTimingFunction: "linear",
    backgroundColor: "#34d399",
    height: "100%",
    transformOrigin: "left",
  },
  root: {
    backgroundColor: "#111827",
    boxSizing: "border-box",
    color: "#f9fafb",
    display: "flex",
    flexDirection: "column",
    fontFamily: "ui-monospace, monospace",
    height: "100vh",
    justifyContent: "center",
    padding: 120,
  },
  track: {
    backgroundColor: "#374151",
    borderRadius: 8,
    height: 24,
    marginTop: 24,
  },
});

const steps = ["building", "pilot boat", "fleet", "sunrise"];

export default function SeqDeploy() {
  return (
    <div {...stylex.attrs(styles.root)}>
      <div style={{ fontSize: 44 }}>$ northwind deploy</div>
      {steps.map((step, index) => (
        <Clip key={step} start={index * 1000}>
          <div style={{ fontSize: 28, marginTop: 32 }}>✓ {step}</div>
          <div {...stylex.attrs(styles.track)}>
            <div
              {...stylex.attrs(styles.fill)}
              style={{ animationDelay: `${String(index * 1000)}ms` }}
            />
          </div>
        </Clip>
      ))}
    </div>
  );
}
