import * as stylex from "@stylexjs/stylex";

import { Button, Card, Footer, Nav, h2, page } from "../ui.tsx";

const styles = stylex.create({
  body: { display: "flex", gap: 24, padding: "56px 48px" },
  input: {
    borderColor: "#cbd5e1",
    borderRadius: 8,
    borderStyle: "solid",
    borderWidth: 1,
    boxSizing: "border-box",
    fontSize: 15,
    marginTop: 8,
    padding: "12px 14px",
    width: "100%",
  },
  label: { color: "#334155", fontSize: 13, fontWeight: 600 },
  main: { flexGrow: 1 },
  side: { width: 320 },
});

export default function Contact() {
  return (
    <div {...stylex.attrs(page)}>
      <Nav />
      <div {...stylex.attrs(styles.body)}>
        <div {...stylex.attrs(styles.main)}>
          <h2 {...stylex.attrs(h2)}>Talk to a human</h2>
          <Card>
            <label {...stylex.attrs(styles.label)}>
              What runs on the coast?
              <textarea {...stylex.attrs(styles.input)} rows={5} />
            </label>
            <div style={{ marginTop: 16 }}>
              <Button>Send it</Button>
            </div>
          </Card>
        </div>
        <aside {...stylex.attrs(styles.side)}>
          <Card>
            <strong>Bodø harbour office</strong>
            <p style={{ color: "#475569", fontSize: 14, lineHeight: 1.6 }}>
              Sjøgata 12, 8006 Bodø. Open when the ferry is in, which is most of the day.
            </p>
          </Card>
        </aside>
      </div>
      <Footer />
    </div>
  );
}
