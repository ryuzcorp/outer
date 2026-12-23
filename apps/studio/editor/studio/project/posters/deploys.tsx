import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  num: { fontSize: 300, fontWeight: 800, lineHeight: 1, margin: 0 },
  root: {
    backgroundColor: "#fefce8",
    boxSizing: "border-box",
    color: "#713f12",
    display: "flex",
    flexDirection: "column",
    fontFamily: "system-ui, sans-serif",
    height: "100vh",
    justifyContent: "center",
    padding: 80,
  },
});

export default function StoryDeploys() {
  return (
    <div {...stylex.attrs(styles.root)}>
      <p {...stylex.attrs(styles.num)}>48</p>
      <p style={{ fontSize: 40, fontWeight: 700 }}>deploys today. Zero failed.</p>
      <p style={{ fontSize: 24 }}>That is a Tuesday on the coast.</p>
    </div>
  );
}
