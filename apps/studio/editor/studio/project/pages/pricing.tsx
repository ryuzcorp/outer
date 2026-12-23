import * as stylex from "@stylexjs/stylex";

import { Button, Card, Footer, Nav, h2, page, price } from "../ui.tsx";

const styles = stylex.create({
  grid: {
    display: "grid",
    gap: 24,
    gridTemplateColumns: "repeat(3, 1fr)",
    padding: "40px 48px",
  },
  head: { padding: "56px 48px 0" },
  li: { color: "#334155", fontSize: 14, lineHeight: 2 },
  name: { color: "#0f172a", fontSize: 18, fontWeight: 700 },
  per: { color: "#64748b", fontSize: 14 },
  ul: { listStyle: "none", margin: "16px 0 24px", padding: 0 },
});

const tiers = [
  {
    features: ["3 projects", "100 deploys a month", "Community support"],
    name: "Hobby",
    price: "0 kr",
  },
  {
    features: [
      "Unlimited projects",
      "Preview environments",
      "Vipps invoicing",
      "Eleven-minute support",
    ],
    name: "Fjord",
    price: "249 kr",
  },
  {
    features: ["SSO and audit log", "Dedicated regions", "A person on call"],
    name: "Hav",
    price: "2 900 kr",
  },
];

export default function Pricing() {
  return (
    <div {...stylex.attrs(page)}>
      <Nav />
      <div {...stylex.attrs(styles.head)}>
        <h2 {...stylex.attrs(h2)}>One price per boat, not per seat</h2>
        <p style={{ color: "#475569", fontSize: 17 }}>
          Month to month. Cancel while the coffee is still warm.
        </p>
      </div>
      <div {...stylex.attrs(styles.grid)}>
        {tiers.map((tier) => (
          <Card key={tier.name}>
            <div {...stylex.attrs(styles.name)}>{tier.name}</div>
            <div {...stylex.attrs(price)}>
              {tier.price} <span {...stylex.attrs(styles.per)}>/ month</span>
            </div>
            <ul {...stylex.attrs(styles.ul)}>
              {tier.features.map((feature) => (
                <li key={feature} {...stylex.attrs(styles.li)}>
                  ✓ {feature}
                </li>
              ))}
            </ul>
            <Button ghost>{`Choose ${tier.name}`}</Button>
          </Card>
        ))}
      </div>
      <Footer />
    </div>
  );
}
