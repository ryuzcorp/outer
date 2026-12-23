import * as stylex from "@stylexjs/stylex";

import { Avatar, Card, Footer, Nav, h2, page, row } from "../ui.tsx";

const styles = stylex.create({
  body: { padding: "56px 48px" },
  crew: {
    display: "grid",
    gap: 24,
    gridTemplateColumns: "repeat(3, 1fr)",
    marginTop: 32,
  },
  p: { color: "#334155", fontSize: 16, lineHeight: 1.7, maxWidth: 640 },
  person: { alignItems: "center", display: "flex", gap: 12, marginTop: 4 },
});

const crew: [color: string, name: string, role: string][] = [
  ["#0ea5e9", "Liv Hagen", "Infrastructure, Bodø"],
  ["#f59e0b", "Eirik Sol", "Design, Bergen"],
  ["#10b981", "Asta Vik", "Support, Tromsø"],
];

export default function About() {
  return (
    <div {...stylex.attrs(page)}>
      <Nav />
      <div {...stylex.attrs(styles.body)}>
        <h2 {...stylex.attrs(h2)}>Eleven people near the water</h2>
        <p {...stylex.attrs(styles.p)}>
          We started Northwind in a boathouse with one rule: the ferry timetable outranks our deploy
          treadmill. Everything since — pilot boats, warm rollbacks, eleven-minute replies — follows
          from that.
        </p>
        <div {...stylex.attrs(styles.crew)}>
          {crew.map(([color, name, role]) => (
            <Card key={name}>
              <div {...stylex.attrs(row)} style={{ alignItems: "center" }}>
                <Avatar color={color} name={name} />
                <div {...stylex.attrs(styles.person)}>
                  <div>
                    <strong>{name}</strong>
                    <div style={{ color: "#64748b", fontSize: 13 }}>{role}</div>
                  </div>
                </div>
              </div>
            </Card>
          ))}
        </div>
      </div>
      <Footer />
    </div>
  );
}
