import * as stylex from "@stylexjs/stylex";

import { Badge, Button, Card, h1, lead, page } from "../ui.tsx";

const styles = stylex.create({
  body: { padding: "32px 20px 48px" },
  card: { marginTop: 16 },
  top: {
    alignItems: "center",
    display: "flex",
    justifyContent: "space-between",
    padding: "16px 20px",
  },
});

export default function MobileLanding() {
  return (
    <div {...stylex.attrs(page)}>
      <div {...stylex.attrs(styles.top)}>
        <strong>Northwind</strong>
        <Badge>Menu</Badge>
      </div>
      <div {...stylex.attrs(styles.body)}>
        <Badge>New: fjord regions</Badge>
        <h1 {...stylex.attrs(h1)} style={{ fontSize: 38 }}>
          Shipping software across the fjords
        </h1>
        <p {...stylex.attrs(lead)}>Deploys in seconds, invoices in kroner.</p>
        <div style={{ marginTop: 24 }}>
          <Button>Start free</Button>
        </div>
        <div {...stylex.attrs(styles.card)}>
          <Card>Deploys in seconds. Rollbacks in one tap.</Card>
        </div>
        <div {...stylex.attrs(styles.card)}>
          <Card>Support that answers in eleven minutes.</Card>
        </div>
      </div>
    </div>
  );
}
