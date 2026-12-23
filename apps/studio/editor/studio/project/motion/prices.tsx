import * as stylex from "@stylexjs/stylex";
import { Clip } from "areia";

const pop = stylex.keyframes({
  from: { opacity: 0, transform: "scale(0.8)" },
  to: { opacity: 1, transform: "scale(1)" },
});

const styles = stylex.create({
  price: {
    animationDuration: "0.9s",
    animationFillMode: "both",
    animationName: pop,
    backgroundColor: "#fff",
    borderRadius: 20,
    color: "#0f172a",
    marginTop: 32,
    padding: "40px 64px",
    textAlign: "center",
  },
  root: {
    alignItems: "center",
    backgroundImage: "linear-gradient(150deg, #fef3c7, #fdba74)",
    boxSizing: "border-box",
    color: "#7c2d12",
    display: "flex",
    flexDirection: "column",
    fontFamily: "system-ui, sans-serif",
    height: "100vh",
    justifyContent: "center",
  },
});

export default function SeqPrices() {
  return (
    <div {...stylex.attrs(styles.root)}>
      <div style={{ fontSize: 48, fontWeight: 800 }}>One price per boat</div>
      <Clip start={500}>
        <div {...stylex.attrs(styles.price)}>
          <div style={{ fontSize: 28 }}>Hobby</div>
          <div style={{ fontSize: 96, fontWeight: 800 }}>0 kr</div>
        </div>
      </Clip>
      <Clip start={1800}>
        <div {...stylex.attrs(styles.price)}>
          <div style={{ fontSize: 28 }}>Fjord</div>
          <div style={{ fontSize: 96, fontWeight: 800 }}>249 kr</div>
        </div>
      </Clip>
    </div>
  );
}
