import * as stylex from "@stylexjs/stylex";

import { Button, Footer, Nav, h1, lead, page } from "../ui.tsx";

const styles = stylex.create({
  center: { padding: "120px 48px", textAlign: "center" },
  code: { color: "#cbd5e1", fontSize: 120, fontWeight: 800, margin: 0 },
});

export default function NotFound() {
  return (
    <div {...stylex.attrs(page)}>
      <Nav />
      <div {...stylex.attrs(styles.center)}>
        <p {...stylex.attrs(styles.code)}>404</p>
        <h1 {...stylex.attrs(h1)}>This page sailed without us</h1>
        <p {...stylex.attrs(lead)}>The link is old, or the page moved harbours.</p>
        <div style={{ marginTop: 28 }}>
          <Button>Back to shore</Button>
        </div>
      </div>
      <Footer />
    </div>
  );
}
