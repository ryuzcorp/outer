import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  root: {
    backgroundImage: "linear-gradient(180deg, #ecfdf5 0%, #6ee7b7 55%, #0ea5e9 100%)",
    boxSizing: "border-box",
    color: "#064e3b",
    display: "flex",
    flexDirection: "column",
    fontFamily: "system-ui, sans-serif",
    height: "100vh",
    justifyContent: "flex-end",
    padding: 96,
  },
  title: { fontSize: 110, fontWeight: 800, lineHeight: 1, margin: 0 },
});

export default function PosterFjord() {
  return (
    <div {...stylex.attrs(styles.root)}>
      <p {...stylex.attrs(styles.title)}>
        Fjord
        <br />
        regions live
      </p>
      <p style={{ fontSize: 24 }}>Two new harbours, same quiet water.</p>
    </div>
  );
}
