import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  foot: { fontSize: 22, marginTop: 24, opacity: 0.9 },
  root: {
    backgroundImage: "linear-gradient(150deg, #fef3c7, #f59e0b 55%, #ef4444)",
    boxSizing: "border-box",
    color: "#451a03",
    display: "flex",
    flexDirection: "column",
    fontFamily: "system-ui, sans-serif",
    height: "100vh",
    justifyContent: "center",
    padding: 96,
  },
  title: { fontSize: 132, fontWeight: 800, lineHeight: 0.95, margin: 0 },
});

export default function PosterHarvest() {
  return (
    <div {...stylex.attrs(styles.root)}>
      <p {...stylex.attrs(styles.title)}>
        Harvest
        <br />
        release
      </p>
      <p {...stylex.attrs(styles.foot)}>December · every region · no downtime</p>
    </div>
  );
}
