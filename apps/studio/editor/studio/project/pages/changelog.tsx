import * as stylex from "@stylexjs/stylex";

import { Badge, Footer, Nav, h2, page } from "../ui.tsx";

const styles = stylex.create({
  body: { margin: "0 auto", maxWidth: 720, padding: "56px 24px" },
  entry: { marginTop: 32 },
  li: { color: "#334155", fontSize: 15, lineHeight: 1.8 },
  ul: { margin: "12px 0 0", paddingLeft: 20 },
});

const releases: [month: string, items: string[]][] = [
  [
    "December",
    [
      "Fjord regions are live",
      "Warm rollbacks keep three builds",
      "Vipps invoicing for every tier",
    ],
  ],
  [
    "November",
    [
      "Pilot boats for all fleets",
      "Median reply down to eleven minutes",
      "New harbour office in Bodø",
    ],
  ],
  ["October", ["Preview environments", "Dark-mode dashboard", "Fish-counter API in beta"]],
];

export default function Changelog() {
  return (
    <div {...stylex.attrs(page)}>
      <Nav />
      <div {...stylex.attrs(styles.body)}>
        <h2 {...stylex.attrs(h2)}>Changelog</h2>
        {releases.map(([month, items]) => (
          <div key={month} {...stylex.attrs(styles.entry)}>
            <Badge>{month}</Badge>
            <ul {...stylex.attrs(styles.ul)}>
              {items.map((item) => (
                <li key={item} {...stylex.attrs(styles.li)}>
                  {item}
                </li>
              ))}
            </ul>
          </div>
        ))}
      </div>
      <Footer />
    </div>
  );
}
