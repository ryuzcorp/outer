import * as stylex from "@stylexjs/stylex";

const shimmer = stylex.keyframes({
  "0%": { backgroundPosition: "-800px 0" },
  "100%": { backgroundPosition: "800px 0" },
});

const styles = stylex.create({
  glow: {
    animationDuration: "3s",
    animationIterationCount: "infinite",
    animationName: shimmer,
    animationTimingFunction: "linear",
    backgroundImage: "linear-gradient(100deg, #0f172a 40%, #4f46e5 50%, #0f172a 60%)",
    backgroundSize: "800px 100%",
    fontSize: 120,
    fontWeight: 800,
  },
  root: {
    alignItems: "center",
    backgroundColor: "#0f172a",
    boxSizing: "border-box",
    color: "#fff",
    display: "flex",
    flexDirection: "column",
    fontFamily: "system-ui, sans-serif",
    height: "100vh",
    justifyContent: "center",
  },
});

export default function SeqShimmer() {
  return (
    <div {...stylex.attrs(styles.root)}>
      <p {...stylex.attrs(styles.glow)}>Northwind</p>
      <p style={{ color: "#94a3b8", fontSize: 28 }}>quiet backbone, loud results</p>
    </div>
  );
}
