import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  bubble: {
    backgroundColor: "#fff",
    borderRadius: 28,
    color: "#0f172a",
    fontSize: 34,
    fontWeight: 600,
    marginTop: 24,
    maxWidth: 800,
    padding: "32px 40px",
  },
  root: {
    backgroundColor: "#0ea5e9",
    boxSizing: "border-box",
    color: "#fff",
    display: "flex",
    flexDirection: "column",
    fontFamily: "system-ui, sans-serif",
    height: "100vh",
    justifyContent: "center",
    padding: 80,
  },
});

export default function StoryQuote() {
  return (
    <div {...stylex.attrs(styles.root)}>
      <p style={{ fontSize: 26 }}>SVOLVÆR SJØMAT SAYS</p>
      <div {...stylex.attrs(styles.bubble)}>
        “The ticket machine worked before sunrise. Nobody called us.”
      </div>
    </div>
  );
}
