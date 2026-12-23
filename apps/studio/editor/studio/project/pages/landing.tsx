import * as stylex from "@stylexjs/stylex";

import { Badge, Button, Card, Footer, Nav, h1, lead, page, row } from "../ui.tsx";

const styles = stylex.create({
  grid: {
    display: "grid",
    gap: 24,
    gridTemplateColumns: "repeat(3, 1fr)",
    marginTop: 40,
  },
  hero: { padding: "72px 48px 24px" },
  logos: {
    color: "#94a3b8",
    display: "flex",
    fontSize: 14,
    fontWeight: 600,
    gap: 32,
    marginTop: 32,
  },
  quote: {
    color: "#334155",
    fontSize: 15,
    lineHeight: 1.6,
    margin: "12px 0 0",
  },
  who: { color: "#64748b", fontSize: 13, marginTop: 12 },
});

export default function Landing() {
  return (
    <div {...stylex.attrs(page)}>
      <Nav />
      <section {...stylex.attrs(styles.hero)}>
        <Badge>New: fjord regions are live</Badge>
        <h1 {...stylex.attrs(h1)}>Shipping software across the fjords</h1>
        <p {...stylex.attrs(lead)}>
          Northwind is the quiet backbone of thirty coastal teams: deploys in seconds, invoices in
          kroner, and support from people who answer.
        </p>
        <div {...stylex.attrs(row)} style={{ marginTop: 28 }}>
          <Button>Start free</Button>
          <Button ghost>Read the docs</Button>
        </div>
        <div {...stylex.attrs(styles.logos)}>
          <span>Hurtigruten</span>
          <span>Vy</span>
          <span>Posten</span>
          <span>Equinor</span>
        </div>
      </section>
      <section style={{ padding: "24px 48px" }}>
        <div {...stylex.attrs(styles.grid)}>
          <Card>
            <strong>Deploys in seconds</strong>
            <p {...stylex.attrs(styles.quote)}>
              Push to main and watch it sail out. Rollbacks are one click.
            </p>
          </Card>
          <Card>
            <strong>Invoices in kroner</strong>
            <p {...stylex.attrs(styles.quote)}>
              VAT handled, Vipps accepted, accountants unbothered.
            </p>
          </Card>
          <Card>
            <strong>Support that answers</strong>
            <p {...stylex.attrs(styles.quote)}>
              Median first reply eleven minutes, in Norwegian or English.
            </p>
            <p {...stylex.attrs(styles.who)}>— Marit, Svolvær Sjømat</p>
          </Card>
        </div>
      </section>
      <Footer />
    </div>
  );
}
