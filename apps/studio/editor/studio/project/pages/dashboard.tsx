import * as stylex from "@stylexjs/stylex";

import { Badge, Card, Footer, Nav, h2, page } from "../ui.tsx";

const styles = stylex.create({
  body: { padding: "40px 48px" },
  grid: {
    display: "grid",
    gap: 20,
    gridTemplateColumns: "repeat(4, 1fr)",
    marginTop: 24,
  },
  kpi: { color: "#0f172a", fontSize: 34, fontWeight: 800 },
  label: { color: "#64748b", fontSize: 13 },
  table: { borderCollapse: "collapse", marginTop: 24, width: "100%" },
  td: {
    borderBottomColor: "#e2e8f0",
    borderBottomStyle: "solid",
    borderBottomWidth: 1,
    color: "#334155",
    fontSize: 14,
    padding: "12px 8px",
  },
  th: {
    color: "#64748b",
    fontSize: 12,
    fontWeight: 600,
    padding: "8px",
    textAlign: "left",
    textTransform: "uppercase",
  },
});

const boats: [boat: string, route: string, channel: string, build: number][] = [
  ["MS Fjordbris", "Bodø → Svolvær", "Live", 412],
  ["MS Havblikk", "Tromsø → Harstad", "Live", 388],
  ["MS Saltstraum", "Pilot boat", "Canary", 97],
  ["MS Nordlys", "Ålesund → Bergen", "Live", 401],
];

export default function Dashboard() {
  return (
    <div {...stylex.attrs(page)}>
      <Nav />
      <div {...stylex.attrs(styles.body)}>
        <Badge>Fleet overview · updated just now</Badge>
        <h2 {...stylex.attrs(h2)}>Good morning, fleet</h2>
        <div {...stylex.attrs(styles.grid)}>
          <Card>
            <div {...stylex.attrs(styles.label)}>Deploys today</div>
            <div {...stylex.attrs(styles.kpi)}>48</div>
          </Card>
          <Card>
            <div {...stylex.attrs(styles.label)}>Median build</div>
            <div {...stylex.attrs(styles.kpi)}>41 s</div>
          </Card>
          <Card>
            <div {...stylex.attrs(styles.label)}>Failed</div>
            <div {...stylex.attrs(styles.kpi)}>0</div>
          </Card>
          <Card>
            <div {...stylex.attrs(styles.label)}>Median reply</div>
            <div {...stylex.attrs(styles.kpi)}>11 min</div>
          </Card>
        </div>
        <table {...stylex.attrs(styles.table)}>
          <thead>
            <tr>
              <th {...stylex.attrs(styles.th)}>Boat</th>
              <th {...stylex.attrs(styles.th)}>Route</th>
              <th {...stylex.attrs(styles.th)}>Channel</th>
              <th {...stylex.attrs(styles.th)}>Build</th>
            </tr>
          </thead>
          <tbody>
            {boats.map(([boat, route, channel, build]) => (
              <tr key={boat}>
                <td {...stylex.attrs(styles.td)}>{boat}</td>
                <td {...stylex.attrs(styles.td)}>{route}</td>
                <td {...stylex.attrs(styles.td)}>{channel}</td>
                <td {...stylex.attrs(styles.td)}>#{build}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      <Footer />
    </div>
  );
}
