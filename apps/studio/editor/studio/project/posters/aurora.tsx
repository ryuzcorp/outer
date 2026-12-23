import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  root: {
    backgroundImage: "linear-gradient(160deg, #831843, #db2777 60%, #fbbf24)",
    boxSizing: "border-box",
    color: "#fff",
    display: "flex",
    flexDirection: "column",
    fontFamily: "system-ui, sans-serif",
    height: "100vh",
    justifyContent: "flex-end",
    padding: 80,
  },
  title: { fontSize: 104, fontWeight: 800, lineHeight: 1, margin: 0 },
});

export default function StoryAurora() {
  return (
    <div {...stylex.attrs(styles.root)}>
      <p {...stylex.attrs(styles.title)}>Aurora deploy</p>
      <p style={{ fontSize: 26 }}>Watch build #412 sail under the lights.</p>
    </div>
  );
}
