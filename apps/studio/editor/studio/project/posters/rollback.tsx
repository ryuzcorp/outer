import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  root: {
    alignItems: "center",
    backgroundImage: "repeating-linear-gradient(45deg, #4f46e5 0 40px, #4338ca 40px 80px)",
    boxSizing: "border-box",
    color: "#fff",
    display: "flex",
    flexDirection: "column",
    fontFamily: "system-ui, sans-serif",
    height: "100vh",
    justifyContent: "center",
  },
  title: { fontSize: 116, fontWeight: 800, margin: 0 },
});

export default function PosterRollback() {
  return (
    <div {...stylex.attrs(styles.root)}>
      <p {...stylex.attrs(styles.title)}>One-click</p>
      <p {...stylex.attrs(styles.title)}>rollback</p>
    </div>
  );
}
