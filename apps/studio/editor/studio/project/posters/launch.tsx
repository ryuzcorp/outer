import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  kick: {
    fontSize: 24,
    fontWeight: 700,
    letterSpacing: 6,
    margin: 0,
    opacity: 0.85,
  },
  root: {
    alignItems: "center",
    backgroundImage: "linear-gradient(150deg, #0f172a, #4f46e5 70%, #0ea5e9)",
    boxSizing: "border-box",
    color: "#fff",
    display: "flex",
    flexDirection: "column",
    fontFamily: "system-ui, sans-serif",
    height: "100vh",
    justifyContent: "center",
    textAlign: "center",
  },
  title: {
    fontSize: 120,
    fontWeight: 800,
    letterSpacing: -3,
    lineHeight: 1,
    margin: "16px 0 0",
  },
});

export default function PosterLaunch() {
  return (
    <div {...stylex.attrs(styles.root)}>
      <p {...stylex.attrs(styles.kick)}>NORTHWIND</p>
      <p {...stylex.attrs(styles.title)}>
        Ship it
        <br />
        before sunrise
      </p>
    </div>
  );
}
