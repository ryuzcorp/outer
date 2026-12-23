import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  root: {
    backgroundColor: "#fff7ed",
    boxSizing: "border-box",
    color: "#7c2d12",
    display: "flex",
    flexDirection: "column",
    fontFamily: "system-ui, sans-serif",
    height: "100vh",
    justifyContent: "center",
    padding: 96,
  },
  rule: {
    backgroundColor: "#ea580c",
    height: 12,
    margin: "24px 0",
    width: 160,
  },
  title: { fontSize: 124, fontWeight: 800, lineHeight: 1, margin: 0 },
});

export default function PosterKroner() {
  return (
    <div {...stylex.attrs(styles.root)}>
      <p {...stylex.attrs(styles.title)}>Invoices in kroner</p>
      <div {...stylex.attrs(styles.rule)} />
      <p style={{ fontSize: 26 }}>VAT handled. Vipps accepted.</p>
    </div>
  );
}
