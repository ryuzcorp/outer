import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  root: {
    alignItems: "center",
    backgroundImage: "linear-gradient(180deg, #cffafe, #fff 70%)",
    boxSizing: "border-box",
    color: "#164e63",
    display: "flex",
    flexDirection: "column",
    fontFamily: "system-ui, sans-serif",
    height: "100vh",
    justifyContent: "center",
    textAlign: "center",
  },
  title: { fontSize: 100, fontWeight: 800, lineHeight: 1, margin: 0 },
});

export default function StoryFerry() {
  return (
    <div {...stylex.attrs(styles.root)}>
      <p style={{ fontSize: 120, margin: 0 }}>⛴</p>
      <p {...stylex.attrs(styles.title)}>The 7 AM ferry runs on us</p>
    </div>
  );
}
