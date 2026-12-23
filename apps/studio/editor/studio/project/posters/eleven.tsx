import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  big: { fontSize: 200, fontWeight: 800, lineHeight: 1, margin: 0 },
  root: {
    alignItems: "center",
    backgroundColor: "#0f172a",
    boxSizing: "border-box",
    color: "#e2e8f0",
    display: "flex",
    flexDirection: "column",
    fontFamily: "system-ui, sans-serif",
    height: "100vh",
    justifyContent: "center",
    textAlign: "center",
  },
  sub: { color: "#0ea5e9", fontSize: 28, fontWeight: 600, marginTop: 16 },
});

export default function PosterEleven() {
  return (
    <div {...stylex.attrs(styles.root)}>
      <p {...stylex.attrs(styles.big)}>11 min</p>
      <p {...stylex.attrs(styles.sub)}>median reply, day and night</p>
    </div>
  );
}
