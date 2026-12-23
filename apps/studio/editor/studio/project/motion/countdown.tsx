import * as stylex from "@stylexjs/stylex";

const count = stylex.keyframes({
  from: { opacity: 0, transform: "scale(0.6)" },
  to: { opacity: 1, transform: "scale(1)" },
});

const styles = stylex.create({
  num: {
    animationDuration: "0.8s",
    animationFillMode: "both",
    animationName: count,
    fontSize: 300,
    fontWeight: 800,
    lineHeight: 1,
    margin: 0,
  },
  root: {
    alignItems: "center",
    backgroundColor: "#fefce8",
    boxSizing: "border-box",
    color: "#713f12",
    display: "flex",
    flexDirection: "column",
    fontFamily: "system-ui, sans-serif",
    height: "100vh",
    justifyContent: "center",
  },
});

const numbers = ["3", "2", "1", "sail"];

export default function SeqCountdown() {
  return (
    <div {...stylex.attrs(styles.root)}>
      {numbers.map((number, index) => (
        <div
          key={number}
          {...stylex.attrs(styles.num)}
          style={{
            animationDelay: `${String(index * 900)}ms`,
            display: index === 0 ? undefined : "none",
          }}
        >
          {number}
        </div>
      ))}
    </div>
  );
}
