import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  root: {
    alignItems: "center",
    backgroundColor: "#111827",
    boxSizing: "border-box",
    color: "#f9fafb",
    display: "flex",
    flexDirection: "column",
    fontFamily: "ui-monospace, monospace",
    height: "100vh",
    justifyContent: "center",
    padding: 80,
  },
  term: { fontSize: 30, lineHeight: 2 },
});

export default function StoryTerminal() {
  return (
    <div {...stylex.attrs(styles.root)}>
      <div {...stylex.attrs(styles.term)}>
        <div>$ northwind deploy</div>
        <div style={{ color: "#34d399" }}>✓ pilot boat live in 41s</div>
        <div style={{ color: "#34d399" }}>✓ fleet live in 3m 12s</div>
        <div style={{ color: "#6ee7b7" }}>$ enjoy the sunrise_</div>
      </div>
    </div>
  );
}
