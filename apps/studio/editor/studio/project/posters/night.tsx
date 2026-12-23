import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  root: {
    alignItems: "center",
    backgroundImage: "linear-gradient(180deg, #1e1b4b, #312e81 50%, #0ea5e9)",
    boxSizing: "border-box",
    color: "#fff",
    display: "flex",
    flexDirection: "column",
    fontFamily: "system-ui, sans-serif",
    height: "100vh",
    justifyContent: "center",
    padding: 80,
    textAlign: "center",
  },
  title: { fontSize: 96, fontWeight: 800, lineHeight: 1.05, margin: 0 },
});

export default function StoryNight() {
  return (
    <div {...stylex.attrs(styles.root)}>
      <p style={{ fontSize: 26, letterSpacing: 8 }}>POLAR NIGHT</p>
      <p {...stylex.attrs(styles.title)}>We answer at 3 AM</p>
      <p style={{ fontSize: 24, opacity: 0.85 }}>Swipe up to meet the night shift</p>
    </div>
  );
}
