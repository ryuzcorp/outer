import * as stylex from "@stylexjs/stylex";

import { Card, Footer, Nav, h2, page } from "../ui.tsx";

const styles = stylex.create({
  body: { padding: "56px 48px" },
  grid: {
    display: "grid",
    gap: 24,
    gridTemplateColumns: "1fr 1fr",
    marginTop: 32,
  },
  p: { color: "#334155", fontSize: 15, lineHeight: 1.7 },
});

const features: [title: string, body: string][] = [
  [
    "Pilot boats",
    "Every change rolls to one region first, then the fleet. Customers notice nothing, which is the point.",
  ],
  [
    "Warm rollbacks",
    "The last three builds stay warm, so going back takes seconds instead of a postmortem.",
  ],
  [
    "Kroner invoicing",
    "VAT handled and Vipps accepted. Your accountant will not email you about us.",
  ],
  [
    "Harbour regions",
    "Hardware you can point at from the office window, powered like the fjords demand.",
  ],
];

export default function Features() {
  return (
    <div {...stylex.attrs(page)}>
      <Nav />
      <div {...stylex.attrs(styles.body)}>
        <h2 {...stylex.attrs(h2)}>Built for boats that cannot wait</h2>
        <div {...stylex.attrs(styles.grid)}>
          {features.map(([title, body]) => (
            <Card key={title}>
              <strong>{title}</strong>
              <p {...stylex.attrs(styles.p)}>{body}</p>
            </Card>
          ))}
        </div>
      </div>
      <Footer />
    </div>
  );
}
